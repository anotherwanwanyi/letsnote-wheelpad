// Synthetic tests for gesture arbitration and FSM state transitions.

use std::f64::consts::PI;

use letsnote_wheelpad::config::Scroll;
use letsnote_wheelpad::detector::{CircularDetector, TouchSample};
use letsnote_wheelpad::fsm::{Action, Fsm, FsmState, ScrollAxis, TouchFrame, TrackedTouch};

const PRIMARY_TRACKING_ID: i32 = 100;

fn default_scroll() -> Scroll {
    Scroll::default()
}

fn lift() -> TouchFrame {
    TouchFrame {
        contact: false,
        buttons_pressed: false,
        touches: Vec::new(),
    }
}

fn touch(x: i32, y: i32) -> TouchFrame {
    touch_frame(&[(0, PRIMARY_TRACKING_ID, x, y)])
}

fn touch_frame(touches: &[(usize, i32, i32, i32)]) -> TouchFrame {
    TouchFrame {
        contact: !touches.is_empty(),
        buttons_pressed: false,
        touches: touches
            .iter()
            .map(|&(slot, tracking_id, x, y)| TrackedTouch {
                slot,
                tracking_id,
                pos: TouchSample { x, y },
            })
            .collect(),
    }
}

fn drive(
    fsm: &mut Fsm,
    detector: &mut CircularDetector,
    scroll: &Scroll,
    frames: &[TouchFrame],
) -> Vec<Action> {
    let mut acc = Vec::new();
    for f in frames {
        let action = fsm.step(f, detector, scroll);
        if !matches!(action, Action::None) {
            acc.push(action);
        }
    }
    acc
}

#[test]
fn idle_to_contact_on_touchdown_inside_dead_zone() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    let _ = drive(&mut fsm, &mut det, &scroll, &[touch(510, 510)]);
    assert_eq!(fsm.state(), FsmState::Contact);
}

#[test]
fn idle_to_moving_on_touchdown_outside_dead_zone() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    let _ = drive(&mut fsm, &mut det, &scroll, &[touch(720, 500)]); // r = 220
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));
}

#[test]
fn contact_to_idle_on_lift() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    drive(&mut fsm, &mut det, &scroll, &[touch(510, 510), lift()]);
    assert!(matches!(fsm.state(), FsmState::Idle));
}

#[test]
fn contact_does_not_engage_on_cross_gate_movement() {
    // Under the strict Windows dead-zone semantics, once trapped in
    // Contact, even sliding outside the gate does not engage Moving.
    // The user must lift and re-touch.
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    // Touch inside dead zone, then slide outside.
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[touch(510, 510), touch(550, 500), touch(720, 500)],
    );
    assert_eq!(
        fsm.state(),
        FsmState::Contact,
        "expected to stay in Contact, got {:?}",
        fsm.state()
    );
}

#[test]
fn moving_to_idle_on_lift_before_engagement() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    drive(&mut fsm, &mut det, &scroll, &[touch(720, 500), lift()]);
    assert!(matches!(fsm.state(), FsmState::Idle));
}

#[test]
fn moving_to_passthrough_on_slip_back_into_dead_zone() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    // Engage outside, then slip back inside.
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[touch(720, 500), touch(550, 500)],
    );
    assert!(matches!(fsm.state(), FsmState::Passthrough));
}

#[test]
fn moving_to_scrolling_on_early_curved_sweep() {
    // Three samples forming a curved sweep past π/24 engage Scrolling.
    // Candidate frames are held by the runtime until this transition.
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // engage_start at angle 0, r=220
    let start = touch(720, 500);
    // Two 11.25° curved steps exceed the 7.5° intent threshold.
    let mid_theta = PI / 16.0;
    let mid = touch(
        500 + (220.0 * mid_theta.cos()).round() as i32,
        500 + (220.0 * mid_theta.sin()).round() as i32,
    );
    let theta = PI / 8.0;
    let end_x = 500 + (220.0 * theta.cos()).round() as i32;
    let end_y = 500 + (220.0 * theta.sin()).round() as i32;
    let end = touch(end_x, end_y);

    drive(&mut fsm, &mut det, &scroll, &[start, mid, end]);
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
}

#[test]
fn clockwise_early_curved_sweep_also_enters_scrolling() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let frames: Vec<_> = (0..=2)
        .map(|i| {
            let theta = -(i as f64) * PI / 16.0;
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    drive(&mut fsm, &mut det, &scroll, &frames);

    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
}

#[test]
fn dense_real_scale_circle_enters_scrolling_at_the_early_threshold() {
    // The real device reports 0..771 on both axes. Use its approximate
    // centre/radius and dense 2° steps rather than the much larger jumps
    // used by the original idealised tests.
    let mut fsm = Fsm::new(385, 385);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    let frames: Vec<_> = (0..=4)
        .map(|i| {
            let theta = i as f64 * PI / 90.0;
            touch(
                385 + (340.0 * theta.cos()).round() as i32,
                385 + (340.0 * theta.sin()).round() as i32,
            )
        })
        .collect();

    drive(&mut fsm, &mut det, &scroll, &frames);
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
}

#[test]
fn radial_sample_jitter_does_not_reject_a_circle() {
    let mut fsm = Fsm::new(385, 385);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    let radii = [340.0, 344.0, 338.0, 343.0, 340.0];
    let frames: Vec<_> = radii
        .iter()
        .enumerate()
        .map(|(i, radius)| {
            let theta = i as f64 * PI / 90.0;
            touch(
                385 + (radius * theta.cos()).round() as i32,
                385 + (radius * theta.sin()).round() as i32,
            )
        })
        .collect();

    drive(&mut fsm, &mut det, &scroll, &frames);
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
}

#[test]
fn inconclusive_motion_past_early_threshold_stays_pending() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // A short tangent has crossed 7.5°, but three straight samples are
    // not enough evidence to permanently reject a developing circle.
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[touch(720, 500), touch(720, 520), touch(720, 540)],
    );
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));
}

#[test]
fn inconclusive_start_can_still_develop_into_a_circle() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Begin with the same short tangent as above, then bend onto the
    // r=220 circle. The old eager fallback entered Passthrough after the
    // third sample and could never recognise the fourth.
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[
            touch(720, 500),
            touch(720, 520),
            touch(720, 540),
            touch(713, 553),
        ],
    );
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
}

#[test]
fn sustained_tangential_straight_line_becomes_passthrough() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Once the tangent reaches the larger straight-line decision angle,
    // its lack of curvature is clear enough to choose pointer input.
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[
            touch(720, 500),
            touch(720, 520),
            touch(720, 540),
            touch(720, 560),
            touch(720, 580),
        ],
    );
    assert!(matches!(fsm.state(), FsmState::Passthrough));
}

#[test]
fn pending_samples_preheat_scroll_detector() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Frames 0..=2 enter Scrolling { locked: false }; frames 3..=6 complete
    // the 4-frame early-preemption window and flush the preheated delta.
    let frames: Vec<_> = (0..=6)
        .map(|i| {
            let theta = i as f64 * PI / 16.0;
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    let actions = drive(&mut fsm, &mut det, &scroll, &frames);
    assert!(matches!(
        fsm.state(),
        FsmState::Scrolling { locked: true, .. }
    ));
    assert!(
        !actions.is_empty(),
        "held intent samples should contribute to the first scroll tick once locked"
    );
}

#[test]
fn runtime_can_cancel_a_stalled_pending_candidate() {
    let mut fsm = Fsm::new(500, 500);
    let mut detector = CircularDetector::new();
    let scroll = default_scroll();

    let actions = drive(&mut fsm, &mut detector, &scroll, &[touch(720, 500)]);
    assert!(actions.is_empty());
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));

    assert!(fsm.cancel_pending());
    assert_eq!(fsm.state(), FsmState::Passthrough);
    assert!(!fsm.cancel_pending());

    // Passthrough is sticky for the remainder of this contact stream.
    drive(&mut fsm, &mut detector, &scroll, &[touch(680, 550)]);
    assert_eq!(fsm.state(), FsmState::Passthrough);
}

#[test]
fn scrolling_to_idle_on_lift() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let theta = PI / 8.0;
    let mid_x = 500 + (220.0 * theta.cos()).round() as i32;
    let mid_y = 500 + (220.0 * theta.sin()).round() as i32;
    let mid = touch(mid_x, mid_y);

    drive(&mut fsm, &mut det, &scroll, &[start, early, mid]);
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));

    drive(&mut fsm, &mut det, &scroll, &[lift()]);
    assert_eq!(fsm.state(), FsmState::Idle);
}

#[test]
fn stationary_frames_after_scrolling_do_not_emit_more_ticks() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Ten-degree steps at r=220 are farther apart than the detector's
    // 8-unit sample deadband. The first 20 degrees engage Scrolling;
    // the remaining arc fills the curvature history and emits ticks.
    let moving_frames: Vec<_> = (0..=18)
        .map(|i| {
            let theta = i as f64 * PI / 18.0;
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    let moving_actions = drive(&mut fsm, &mut det, &scroll, &moving_frames);
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
    assert!(
        !moving_actions.is_empty(),
        "the setup gesture must emit at least one scroll tick"
    );

    // Real touchpads may continue sending SYN_REPORT frames with the same
    // coordinates (or sub-deadband jitter) while a finger rests on them.
    // Those frames must not re-integrate the unchanged curvature history.
    let stationary = moving_frames.last().unwrap().clone();
    let stationary_frames = vec![stationary; 100];
    let stationary_actions = drive(&mut fsm, &mut det, &scroll, &stationary_frames);
    assert!(
        stationary_actions.is_empty(),
        "stationary frames unexpectedly emitted {stationary_actions:?}"
    );
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
}

#[test]
fn reverse_vertical_flips_high_resolution_and_legacy_streams() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let mut scroll = default_scroll();
    scroll.reverse_vertical = true;

    let frames: Vec<_> = (0..=18)
        .map(|i| {
            let theta = i as f64 * PI / 18.0;
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    let actions = drive(&mut fsm, &mut det, &scroll, &frames);
    let mut v120 = 0;
    let mut discrete = 0;
    for action in actions {
        if let Action::EmitWheelV(delta) = action {
            v120 += delta.v120;
            discrete += delta.discrete;
        }
    }

    assert!(v120 > 0, "reversed clockwise v120 should be positive");
    assert!(
        discrete > 0,
        "reversed clockwise legacy ticks should be positive"
    );
}

#[test]
fn second_finger_before_capture_prioritizes_multitouch_until_all_lift() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    drive(&mut fsm, &mut det, &scroll, &[touch(720, 500)]);
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));

    // The primary finger has already swept 90 degrees here, well past
    // the circular threshold. The simultaneous second contact must win
    // arbitration before the candidate can be captured.
    let two_fingers = touch_frame(&[(0, PRIMARY_TRACKING_ID, 500, 720), (1, 101, 600, 600)]);
    let actions = drive(&mut fsm, &mut det, &scroll, &[two_fingers]);
    assert!(actions.is_empty());
    assert!(matches!(fsm.state(), FsmState::MultiTouch));

    // Removing the second finger without an all-up frame must not let the
    // remaining finger enter circular scrolling in the middle of a gesture.
    let far_around_the_rim = touch(500, 720);
    let actions = drive(&mut fsm, &mut det, &scroll, &[far_around_the_rim]);
    assert!(actions.is_empty());
    assert!(matches!(fsm.state(), FsmState::MultiTouch));

    drive(&mut fsm, &mut det, &scroll, &[lift()]);
    assert!(matches!(fsm.state(), FsmState::Idle));
}

#[test]
fn gesture_starting_with_multiple_fingers_is_passthrough_only() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let frames: Vec<_> = (0..12)
        .map(|i| {
            let theta = i as f64 * PI / 18.0;
            touch_frame(&[
                (
                    0,
                    PRIMARY_TRACKING_ID,
                    500 + (220.0 * theta.cos()).round() as i32,
                    500 + (220.0 * theta.sin()).round() as i32,
                ),
                (1, 101, 600, 600),
            ])
        })
        .collect();
    let actions = drive(&mut fsm, &mut det, &scroll, &frames);
    assert!(actions.is_empty());
    assert!(matches!(fsm.state(), FsmState::MultiTouch));
}

#[test]
fn captured_scroll_stays_locked_to_original_tracking_id() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();
    const CAPTURED_ID: i32 = 101;
    const ADDED_ID: i32 = 202;

    // Deliberately start in slot 1, then add a lower-numbered slot after
    // capture has locked in. The recognizer must follow the tracking ID,
    // not slot order.
    let start = touch_frame(&[(1, CAPTURED_ID, 720, 500)]);
    let early_theta = PI / 16.0;
    let early = touch_frame(&[(
        1,
        CAPTURED_ID,
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    )]);
    let theta = PI / 8.0;
    let engage = touch_frame(&[(
        1,
        CAPTURED_ID,
        500 + (220.0 * theta.cos()).round() as i32,
        500 + (220.0 * theta.sin()).round() as i32,
    )]);
    drive(&mut fsm, &mut det, &scroll, &[start, early, engage]);
    assert_eq!(
        fsm.state(),
        FsmState::Scrolling {
            tracking_id: CAPTURED_ID,
            axis: ScrollAxis::Vertical,
            locked: false,
        }
    );

    // Advance past the 4-frame early preemption window as a single finger
    // so circular scrolling locks in.
    let lock_in: Vec<_> = (3..=6)
        .map(|i| {
            let theta = i as f64 * PI / 18.0;
            touch_frame(&[(
                1,
                CAPTURED_ID,
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )])
        })
        .collect();
    drive(&mut fsm, &mut det, &scroll, &lock_in);
    assert_eq!(
        fsm.state(),
        FsmState::Scrolling {
            tracking_id: CAPTURED_ID,
            axis: ScrollAxis::Vertical,
            locked: true,
        }
    );

    // Keep moving the captured finger around the rim while a new finger
    // occupies slot 0. Circular scrolling remains active and emits ticks.
    let with_added_finger: Vec<_> = (7..=18)
        .map(|i| {
            let theta = i as f64 * PI / 18.0;
            touch_frame(&[
                (0, ADDED_ID, 510, 510),
                (
                    1,
                    CAPTURED_ID,
                    500 + (220.0 * theta.cos()).round() as i32,
                    500 + (220.0 * theta.sin()).round() as i32,
                ),
            ])
        })
        .collect();
    let actions = drive(&mut fsm, &mut det, &scroll, &with_added_finger);
    assert!(
        !actions.is_empty(),
        "the captured finger should keep producing circular scroll ticks"
    );

    // If the captured finger lifts first, never splice the remaining
    // finger into its trajectory. Ownership is retained until all-up.
    let replacement_motion: Vec<_> = (0..20)
        .map(|i| {
            let theta = i as f64 * PI / 9.0;
            touch_frame(&[(
                0,
                ADDED_ID,
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )])
        })
        .collect();
    let actions = drive(&mut fsm, &mut det, &scroll, &replacement_motion);
    assert!(actions.is_empty());
    assert_eq!(
        fsm.state(),
        FsmState::Scrolling {
            tracking_id: CAPTURED_ID,
            axis: ScrollAxis::Vertical,
            locked: true,
        }
    );

    drive(&mut fsm, &mut det, &scroll, &[lift()]);
    assert_eq!(fsm.state(), FsmState::Idle);
}

#[test]
fn force_idle_resets_state() {
    // Watchdog path: after force_idle the FSM is back at Idle even if
    // it was mid-Scrolling.
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let theta = PI / 8.0;
    let mid = touch(
        500 + (220.0 * theta.cos()).round() as i32,
        500 + (220.0 * theta.sin()).round() as i32,
    );
    drive(&mut fsm, &mut det, &scroll, &[start, early, mid]);
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));

    fsm.force_idle(&mut det);
    assert!(matches!(fsm.state(), FsmState::Idle));
}

#[test]
fn consecutive_circular_gesture_holds_new_touchdown_frame() {
    // Regression test: after a circular gesture lifts, the very next frame
    // from evdev is the first touch-down of the subsequent gesture. It must
    // immediately enter `Moving` (so the runtime holds the touch-down frame)
    // rather than being consumed by a dummy Debounce -> Idle transition that
    // forwards BTN_TOUCH=1 to the virtual touchpad.
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let theta = PI / 8.0;
    let mid = touch(
        500 + (220.0 * theta.cos()).round() as i32,
        500 + (220.0 * theta.sin()).round() as i32,
    );

    drive(&mut fsm, &mut det, &scroll, &[start.clone(), early.clone(), mid.clone(), lift()]);
    assert_eq!(fsm.state(), FsmState::Idle);

    // First frame of the second gesture: must immediately enter Moving.
    drive(&mut fsm, &mut det, &scroll, &[start]);
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));

    // Completing the second gesture's initial curve captures Scrolling again.
    drive(&mut fsm, &mut det, &scroll, &[early, mid]);
    assert!(matches!(fsm.state(), FsmState::Scrolling { .. }));
}

#[test]
fn nearly_straight_tangent_with_quantization_jitter_does_not_capture_scroll() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // A straight tangential stroke with 1-unit integer quantization step
    // (~2.86° local turn) must not be falsely captured as circular scroll.
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[
            touch(720, 500),
            touch(720, 520),
            touch(719, 540),
            touch(719, 560),
            touch(719, 580),
        ],
    );
    assert_eq!(fsm.state(), FsmState::Passthrough);
}

#[test]
fn light_touch_before_btn_touch_is_still_held_in_moving() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Frame 1 reports a valid MT slot tracking ID before BTN_TOUCH flips true.
    let light_frame = TouchFrame {
        contact: false,
        buttons_pressed: false,
        touches: vec![TrackedTouch {
            slot: 0,
            tracking_id: PRIMARY_TRACKING_ID,
            pos: TouchSample { x: 720, y: 500 },
        }],
    };
    drive(&mut fsm, &mut det, &scroll, &[light_frame]);
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));
}

#[test]
fn disabled_scroll_holds_idle() {
    // When scroll.enable = false the daemon keeps reading frames, but
    // the FSM never advances past Idle.
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let mut scroll = default_scroll();
    scroll.enable = false;
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[touch(720, 500), touch(700, 520), lift()],
    );
    assert!(matches!(fsm.state(), FsmState::Idle));
}

#[test]
fn second_finger_during_early_scroll_window_preempts_to_multitouch() {
    // When a user performs a fast 2/3-finger gesture, Finger 1 can land
    // 20-35ms before Finger 2 and briefly cross the 3-sample circular
    // threshold. A second finger arriving during the 4-frame early
    // preemption window (`locked == false`) must preempt `Scrolling`
    // into `MultiTouch`.
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let theta = PI / 8.0;
    let engage = touch(
        500 + (220.0 * theta.cos()).round() as i32,
        500 + (220.0 * theta.sin()).round() as i32,
    );
    drive(&mut fsm, &mut det, &scroll, &[start, early, engage]);
    assert!(matches!(
        fsm.state(),
        FsmState::Scrolling { locked: false, .. }
    ));

    let second_finger = touch_frame(&[(0, PRIMARY_TRACKING_ID, 680, 580), (1, 202, 560, 560)]);
    let actions = drive(&mut fsm, &mut det, &scroll, &[second_finger]);
    assert!(actions.is_empty());
    assert_eq!(fsm.state(), FsmState::MultiTouch);
}

#[test]
fn adaptive_radius_shrinks_outer_ring_proportionally_to_pad_radius() {
    // On CF-FV1 (center = 385, radius = 385), detect_area_width = 0 sets
    // the dead-zone gate to 0.68 * 385 = 261.8 units (~54% outer-ring area
    // instead of 73% under the old hardcoded 200). A touch at r = 230 is
    // trapped in Contact, while a touch at r = 300 enters Moving.
    let mut fsm = Fsm::with_radius(385, 385, 385);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    drive(&mut fsm, &mut det, &scroll, &[touch(385 + 230, 385)]);
    assert_eq!(fsm.state(), FsmState::Contact);

    drive(&mut fsm, &mut det, &scroll, &[lift(), touch(385 + 300, 385)]);
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));
}

#[test]
fn horizontal_scroll_locks_axis_at_capture_and_does_not_flip_mid_circle() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let mut scroll = default_scroll();
    scroll.horizontal_enable = true;

    // 1. Start at angle 0 (east, outside the 45°..135° horizontal sector)
    //    and sweep a full circle through the bottom sector (90°). Every
    //    emitted tick must stay Vertical.
    let vertical_circle: Vec<_> = (0..=36)
        .map(|i| {
            let theta = i as f64 * PI / 18.0;
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    let v_actions = drive(&mut fsm, &mut det, &scroll, &vertical_circle);
    assert!(!v_actions.is_empty());
    assert!(
        v_actions.iter().all(|a| matches!(a, Action::EmitWheelV(_))),
        "vertical gesture flipped to horizontal mid-circle: {v_actions:?}"
    );

    drive(&mut fsm, &mut det, &scroll, &[lift()]);

    // 2. Start at angle 90° (south, inside the 45°..135° horizontal sector)
    //    and sweep past 135°. Every emitted tick must stay Horizontal.
    let horizontal_circle: Vec<_> = (9..=27)
        .map(|i| {
            let theta = i as f64 * PI / 18.0;
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    let h_actions = drive(&mut fsm, &mut det, &scroll, &horizontal_circle);
    assert!(!h_actions.is_empty());
    assert!(
        h_actions.iter().all(|a| matches!(a, Action::EmitWheelH(_))),
        "horizontal gesture flipped to vertical mid-circle: {h_actions:?}"
    );
}

#[test]
fn fine_per_frame_movements_emit_high_frequency_v120_updates() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Engage Scrolling first.
    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let engage_theta = PI / 8.0;
    let engage = touch(
        500 + (220.0 * engage_theta.cos()).round() as i32,
        500 + (220.0 * engage_theta.sin()).round() as i32,
    );
    drive(&mut fsm, &mut det, &scroll, &[start, early, engage]);
    assert!(matches!(
        fsm.state(),
        FsmState::Scrolling { locked: false, .. }
    ));

    // Advance past the 4-frame early-preemption window so Scrolling locks in.
    let lock_frames: Vec<_> = (1..=4)
        .map(|i| {
            let theta = engage_theta + (i as f64) * (0.5 * PI / 180.0);
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    drive(&mut fsm, &mut det, &scroll, &lock_frames);
    assert!(matches!(
        fsm.state(),
        FsmState::Scrolling { locked: true, .. }
    ));

    // Now advance in tiny 0.5° (~1.9 device unit) steps per frame.
    // Under the old 8-unit deadband, these frames were held back for
    // 5 frames at a time; with `push_polar_sample`, nearly every frame
    // emits a smooth 1-2 unit v120 update.
    let base_theta = engage_theta + 4.0 * (0.5 * PI / 180.0);
    let fine_frames: Vec<_> = (1..=6)
        .map(|i| {
            let theta = base_theta + (i as f64) * (0.5 * PI / 180.0);
            touch(
                500 + (220.0 * theta.cos()).round() as i32,
                500 + (220.0 * theta.sin()).round() as i32,
            )
        })
        .collect();
    let actions = drive(&mut fsm, &mut det, &scroll, &fine_frames);
    assert!(
        actions.len() >= 5,
        "expected per-frame high-res updates on fine 2-unit steps, got only {}: {actions:?}",
        actions.len()
    );
}

#[test]
fn held_button_on_outer_ring_touchdown_enters_passthrough_immediately() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Drag-select: user holds physical BTN_LEFT before touching outer ring.
    let mut frame = touch(720, 500);
    frame.buttons_pressed = true;
    let actions = drive(&mut fsm, &mut det, &scroll, &[frame]);
    assert!(actions.is_empty());
    assert_eq!(fsm.state(), FsmState::Passthrough);
}

#[test]
fn button_press_during_moving_flushes_to_passthrough() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    drive(&mut fsm, &mut det, &scroll, &[touch(720, 500)]);
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));

    let mut click = touch(720, 500);
    click.buttons_pressed = true;
    let actions = drive(&mut fsm, &mut det, &scroll, &[click]);
    assert!(actions.is_empty());
    assert_eq!(fsm.state(), FsmState::Passthrough);
}

#[test]
fn button_press_during_early_scroll_preempts_to_passthrough() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let engage_theta = PI / 8.0;
    let engage = touch(
        500 + (220.0 * engage_theta.cos()).round() as i32,
        500 + (220.0 * engage_theta.sin()).round() as i32,
    );
    drive(&mut fsm, &mut det, &scroll, &[start, early, engage]);
    assert!(matches!(
        fsm.state(),
        FsmState::Scrolling { locked: false, .. }
    ));

    let mut click = touch(700, 580);
    click.buttons_pressed = true;
    let actions = drive(&mut fsm, &mut det, &scroll, &[click]);
    assert!(actions.is_empty());
    assert_eq!(fsm.state(), FsmState::Passthrough);
}

#[test]
fn reset_after_resync_enters_passthrough_if_active_else_idle() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    drive(&mut fsm, &mut det, &scroll, &[touch(720, 500)]);
    assert!(matches!(fsm.state(), FsmState::Moving { .. }));

    fsm.reset_after_resync(&mut det, true);
    assert_eq!(fsm.state(), FsmState::Passthrough);

    fsm.reset_after_resync(&mut det, false);
    assert_eq!(fsm.state(), FsmState::Idle);
}

#[test]
fn early_scroll_preemption_buffers_wheel_delta_and_discards_on_second_finger() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let engage_theta = PI / 8.0;
    let engage = touch(
        500 + (220.0 * engage_theta.cos()).round() as i32,
        500 + (220.0 * engage_theta.sin()).round() as i32,
    );

    // Entering Scrolling { locked: false } must buffer wheel delta instead of
    // emitting immediately, so a preempted 2-finger gesture leaks zero ticks.
    let initial_actions = drive(&mut fsm, &mut det, &scroll, &[start, early, engage]);
    assert!(initial_actions.is_empty());
    assert!(matches!(
        fsm.state(),
        FsmState::Scrolling { locked: false, .. }
    ));

    let second_finger = touch_frame(&[(0, PRIMARY_TRACKING_ID, 680, 580), (1, 202, 560, 560)]);
    let preempt_actions = drive(&mut fsm, &mut det, &scroll, &[second_finger]);
    assert!(preempt_actions.is_empty());
    assert_eq!(fsm.state(), FsmState::MultiTouch);
}

#[test]
fn early_scroll_flushes_buffered_delta_on_early_lift() {
    let mut fsm = Fsm::new(500, 500);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    let start = touch(720, 500);
    let early_theta = PI / 16.0;
    let early = touch(
        500 + (220.0 * early_theta.cos()).round() as i32,
        500 + (220.0 * early_theta.sin()).round() as i32,
    );
    let engage_theta = PI / 8.0;
    let engage = touch(
        500 + (220.0 * engage_theta.cos()).round() as i32,
        500 + (220.0 * engage_theta.sin()).round() as i32,
    );
    let pre_lift = drive(&mut fsm, &mut det, &scroll, &[start, early, engage]);
    assert!(pre_lift.is_empty());

    // Lifting during the early-preemption window still flushes the buffered
    // micro-flick scroll delta.
    let on_lift = drive(&mut fsm, &mut det, &scroll, &[lift()]);
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        !on_lift.is_empty(),
        "short circular flick lifting before lock-in should still emit buffered scroll"
    );
}

#[test]
fn short_radial_pointer_stroke_releases_quickly_to_passthrough() {
    let mut fsm = Fsm::with_radius(385, 385, 385);
    let mut det = CircularDetector::new();
    let scroll = default_scroll();

    // Start in the outer ring (r = 350) and move ~20 units radially inward
    // (still outside the 0.68 * 385 ≈ 262 dead-zone gate). This should
    // resolve to Passthrough within 3 samples instead of holding for 40+ units.
    drive(
        &mut fsm,
        &mut det,
        &scroll,
        &[
            touch(385 + 350, 385),
            touch(385 + 340, 385),
            touch(385 + 330, 385),
        ],
    );
    assert_eq!(fsm.state(), FsmState::Passthrough);
}
