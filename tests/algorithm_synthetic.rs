// Synthetic tests for the circular scrolling detector.

use std::f64::consts::PI;

use letsnote_wheelpad::detector::{
    engagement_swept_angle, radial_gate_ok, radial_gate_ok_with_radius, within_horizontal_arc,
    CircularDetector, TouchSample, WheelDelta, TRIGGER_ANGLE,
};

/// Generate N samples around a circle. Y is screen-down, so a positive
/// sweep is clockwise in screen space (consistent with WheelPad's
/// internal sign convention).
fn circle_samples(
    center_x: i32,
    center_y: i32,
    r: f64,
    start_rad: f64,
    total_sweep_rad: f64,
    n: usize,
) -> Vec<TouchSample> {
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / (n - 1).max(1) as f64;
        let theta = start_rad + total_sweep_rad * t;
        let x = center_x + (r * theta.cos()).round() as i32;
        let y = center_y + (r * theta.sin()).round() as i32;
        out.push(TouchSample { x, y });
    }
    out
}

fn run_polar_gesture(
    center_x: i32,
    center_y: i32,
    samples: &[TouchSample],
    sensitivity: i32,
) -> WheelDelta {
    let mut d = CircularDetector::new();
    d.on_gesture_start();
    let mut total = WheelDelta::default();
    for s in samples {
        if d.push_polar_sample(*s) {
            total += d.step_polar(center_x, center_y, sensitivity);
        }
    }
    total
}

#[test]
fn push_polar_sample_filters_stationary_and_one_unit_jitter() {
    let mut d = CircularDetector::new();
    let start = TouchSample { x: 100, y: 100 };

    assert!(d.push_polar_sample(start), "the first sample must be stored");
    assert!(
        !d.push_polar_sample(start),
        "an identical stationary sample must be rejected"
    );
    assert!(
        !d.push_polar_sample(TouchSample { x: 101, y: 100 }),
        "1-unit orthogonal jitter must be rejected"
    );
    assert!(
        d.push_polar_sample(TouchSample { x: 101, y: 101 }),
        "diagonal 1+1 movement (dx^2+dy^2 = 2) must be stored"
    );
    assert!(
        d.push_polar_sample(TouchSample { x: 103, y: 101 }),
        "2-unit movement must be stored"
    );
}

#[test]
fn full_clockwise_circle_emits_negative_ticks() {
    // A clockwise circle in screen-Y-down integrates positive radians;
    // positive overflow returns negative ticks (Windows internal sign
    // convention). Passing the value through to uinput unchanged
    // scrolls DOWN according to the detector's internal sign convention.
    let samples = circle_samples(500, 500, 200.0, 0.0, 2.0 * PI, 40);
    let total = run_polar_gesture(500, 500, &samples, 0);
    assert!(
        total.discrete < 0,
        "clockwise circle should produce negative ticks (got {total:?})"
    );
    assert!(
        total.discrete.abs() >= 1,
        "full circle should produce at least one tick"
    );
    assert!(total.v120 < 0, "clockwise v120 must have the same sign");
}

#[test]
fn full_counterclockwise_circle_emits_positive_ticks() {
    let samples = circle_samples(500, 500, 200.0, 0.0, -2.0 * PI, 40);
    let total = run_polar_gesture(500, 500, &samples, 0);
    assert!(
        total.discrete > 0,
        "counterclockwise circle should produce positive ticks (got {total:?})"
    );
    assert!(total.v120 > 0);
}

#[test]
fn radial_straight_line_produces_zero_ticks() {
    // Purely radial motion along the +X ray from center (500, 500) has zero
    // polar angle displacement and must produce zero wheel output.
    let samples: Vec<_> = (0..20)
        .map(|i| TouchSample {
            x: 550 + i * 10,
            y: 500,
        })
        .collect();
    let total = run_polar_gesture(500, 500, &samples, 0);
    assert_eq!(
        total,
        WheelDelta::default(),
        "radial straight line must not scroll"
    );
}

#[test]
fn large_angular_jumps_are_rejected_as_noise() {
    // Alternating jumps larger than NOISE_REJECT_ANGLE (π/4) around the center
    // must be rejected on every step.
    let samples = [
        TouchSample { x: 700, y: 500 }, // 0°
        TouchSample { x: 500, y: 700 }, // 90°
        TouchSample { x: 300, y: 500 }, // 180°
        TouchSample { x: 500, y: 300 }, // 270°
    ];
    let total = run_polar_gesture(500, 500, &samples, 0);
    assert_eq!(
        total,
        WheelDelta::default(),
        "large >π/4 jumps must be rejected (got {total:?})"
    );
}

#[test]
fn half_circle_does_not_exceed_full() {
    let full = run_polar_gesture(
        500,
        500,
        &circle_samples(500, 500, 200.0, 0.0, 2.0 * PI, 40),
        0,
    );
    let half = run_polar_gesture(500, 500, &circle_samples(500, 500, 200.0, 0.0, PI, 20), 0);
    assert!(full.discrete < 0 && half.discrete < 0);
    assert!(
        half.discrete.abs() <= full.discrete.abs(),
        "half ({half:?}) should not exceed full ({full:?})"
    );
}

#[test]
fn reverse_circle_has_opposite_sign() {
    let cw = run_polar_gesture(
        500,
        500,
        &circle_samples(500, 500, 200.0, 0.0, 2.0 * PI, 40),
        0,
    );
    let ccw = run_polar_gesture(
        500,
        500,
        &circle_samples(500, 500, 200.0, 0.0, -2.0 * PI, 40),
        0,
    );
    assert!(cw.discrete < 0 && ccw.discrete > 0, "cw={cw:?} ccw={ccw:?}");
}

#[test]
fn sign_convention_positive_overflow_yields_negative_tick() {
    // Populate two points, then manually push the accumulator past +π and
    // verify a subsequent polar step drains negative.
    let mut d = CircularDetector::new();
    d.on_gesture_start();
    for s in circle_samples(500, 500, 200.0, 0.0, 0.1, 3) {
        if d.push_polar_sample(s) {
            let _ = d.step_polar(500, 500, 0);
        }
    }
    d.set_accumulator_for_test(PI + 0.01);
    let delta = d.step_polar(500, 500, 0);
    assert_eq!(delta.discrete, -1);
}

#[test]
fn high_resolution_movement_precedes_a_legacy_notch() {
    let samples = circle_samples(385, 385, 340.0, 0.0, 4.0 * PI / 180.0, 3);
    let delta = run_polar_gesture(385, 385, &samples, 0);

    assert_ne!(delta.v120, 0, "the early arc should emit a v120 fraction");
    assert_eq!(
        delta.discrete, 0,
        "the same early arc should not yet emit a whole legacy notch"
    );
}

#[test]
fn stationary_pause_preserves_state_for_high_resolution_resume() {
    let mut detector = CircularDetector::new();
    let initial = circle_samples(385, 385, 340.0, 0.0, 8.0 * PI / 180.0, 3);
    let mut initial_delta = WheelDelta::default();
    for sample in &initial {
        if detector.push_polar_sample(*sample) {
            initial_delta += detector.step_polar(385, 385, 0);
        }
    }
    assert_ne!(initial_delta.v120, 0);

    let stationary = *initial.last().unwrap();
    for _ in 0..100 {
        assert!(!detector.push_polar_sample(stationary));
    }

    let resumed = circle_samples(385, 385, 340.0, 10.0 * PI / 180.0, 0.0, 1)[0];
    assert!(detector.push_polar_sample(resumed));
    let resumed_delta = detector.step_polar(385, 385, 0);
    assert_ne!(
        resumed_delta.v120, 0,
        "resuming the same contact should immediately produce high-res output"
    );
}

#[test]
fn sub_v120_rounding_residue_is_not_lost() {
    // Each accepted step contributes less than half a v120 unit at the
    // lowest sensitivity. Retained floating-point residue must still turn
    // many such steps into visible integer high-resolution movement.
    let samples = circle_samples(0, 0, 5000.0, 0.0, 0.2, 101);
    let delta = run_polar_gesture(0, 0, &samples, -4);

    assert!(
        (-20..=-17).contains(&delta.v120),
        "unexpected accumulated fractional movement: {delta:?}"
    );
    assert_eq!(delta.discrete, 0);
}

#[test]
fn extended_low_sensitivity_reduces_high_resolution_distance() {
    let samples = circle_samples(500, 500, 200.0, 0.0, PI, 40);
    let lowest = run_polar_gesture(500, 500, &samples, -4);
    let previous_lowest = run_polar_gesture(500, 500, &samples, -2);

    assert!(lowest.v120.abs() < previous_lowest.v120.abs());
    assert!(lowest.v120.abs() * 2 <= previous_lowest.v120.abs() + 1);
}

#[test]
fn engagement_swept_angle_is_signed() {
    let start = TouchSample { x: 200, y: 0 };
    let end = TouchSample {
        x: (200.0 * (PI / 4.0).cos()).round() as i32,
        y: (200.0 * (PI / 4.0).sin()).round() as i32,
    };
    let swept = engagement_swept_angle(0, 0, start, end);
    assert!(swept > 0.0);
    assert!((swept - PI / 4.0).abs() < 0.01);

    let swept_rev = engagement_swept_angle(0, 0, end, start);
    assert!(swept_rev < 0.0);
}

#[test]
fn engagement_threshold_pi_over_24() {
    // Use r = 5000 instead of 200 so i32 rounding error
    // (arctan(0.5 / r)) is well below the ±0.001 rad margin we use to
    // straddle the trigger. At r = 200 the rounding error was ~0.0025
    // rad, larger than the margin, which made the boundary test
    // flaky.
    const R: f64 = 5000.0;
    let start = TouchSample { x: R as i32, y: 0 };

    // Just past π/24 (7.5°) → above trigger.
    let theta = TRIGGER_ANGLE + 0.001;
    let end_above = TouchSample {
        x: (R * theta.cos()).round() as i32,
        y: (R * theta.sin()).round() as i32,
    };
    assert!(engagement_swept_angle(0, 0, start, end_above).abs() > TRIGGER_ANGLE);

    // Just shy of π/24 → below trigger.
    let theta = TRIGGER_ANGLE - 0.001;
    let end_below = TouchSample {
        x: (R * theta.cos()).round() as i32,
        y: (R * theta.sin()).round() as i32,
    };
    assert!(engagement_swept_angle(0, 0, start, end_below).abs() < TRIGGER_ANGLE);
}

#[test]
fn radial_gate_default_width_requires_outer_ring() {
    // DetectAreaWidth = 0 → r ≥ 200 units from center.
    assert!(!radial_gate_ok(500, 500, TouchSample { x: 500, y: 500 }, 0));
    assert!(!radial_gate_ok(500, 500, TouchSample { x: 600, y: 500 }, 0)); // r = 100
    assert!(radial_gate_ok(500, 500, TouchSample { x: 700, y: 500 }, 0)); // r = 200
    assert!(radial_gate_ok(500, 500, TouchSample { x: 800, y: 500 }, 0)); // r = 300
}

#[test]
fn radial_gate_max_width_engages_anywhere() {
    // DetectAreaWidth = 10 → r ≥ 0 (whole pad active).
    assert!(radial_gate_ok(500, 500, TouchSample { x: 500, y: 500 }, 10));
    assert!(radial_gate_ok(500, 500, TouchSample { x: 600, y: 500 }, 10));
}

#[test]
fn horizontal_arc_default_45_to_135_is_bottom_edge() {
    // Defaults: horizontal_start=2 → 45°, horizontal_end=6 → 135°.
    // In screen-Y-down, the wedge 45°→90°→135° is the BOTTOM half-rim.
    let south = TouchSample { x: 500, y: 700 }; // dy=+200 → 90°
    let north = TouchSample { x: 500, y: 300 }; // dy=-200 → -90° = 270°
    let east = TouchSample { x: 700, y: 500 };
    let west = TouchSample { x: 300, y: 500 };
    assert!(within_horizontal_arc(500, 500, south, 2, 6));
    assert!(!within_horizontal_arc(500, 500, north, 2, 6));
    assert!(!within_horizontal_arc(500, 500, east, 2, 6));
    assert!(!within_horizontal_arc(500, 500, west, 2, 6));
}

#[test]
fn horizontal_arc_wraparound() {
    // start > end → arc wraps across 0°. start=14 (315°), end=2 (45°)
    // → 315°..360° + 0°..45°.
    let east = TouchSample { x: 700, y: 500 }; // 0°
    let southeast = TouchSample {
        x: 500 + (200.0_f64 * (PI / 4.0).cos()).round() as i32,
        y: 500 + (200.0_f64 * (PI / 4.0).sin()).round() as i32,
    }; // 45°
    let southwest = TouchSample {
        x: 500 + (200.0_f64 * (3.0 * PI / 4.0).cos()).round() as i32,
        y: 500 + (200.0_f64 * (3.0 * PI / 4.0).sin()).round() as i32,
    }; // 135°
    assert!(within_horizontal_arc(500, 500, east, 14, 2));
    assert!(within_horizontal_arc(500, 500, southeast, 14, 2));
    assert!(!within_horizontal_arc(500, 500, southwest, 14, 2));
}

#[test]
fn step_polar_has_no_startup_surge_or_fast_to_slow_ghost_momentum() {
    let mut d = CircularDetector::new();
    let samples = circle_samples(500, 500, 300.0, 0.0, PI / 2.0, 19); // 5° per step
    let mut step_v120 = Vec::new();
    for s in &samples {
        if d.push_polar_sample(*s) {
            let delta = d.step_polar(500, 500, 0);
            if delta.v120 != 0 {
                step_v120.push(delta.v120);
            }
        }
    }
    assert_eq!(step_v120.len(), 18);
    // Every uniform 5° step should produce the same v120 (within ±1 rounding
    // unit), without the 3.5x startup surge of the legacy 20-sample chord
    // curvature moving average.
    let min_v120 = *step_v120.iter().min().unwrap();
    let max_v120 = *step_v120.iter().max().unwrap();
    assert!(
        (max_v120 - min_v120).abs() <= 1,
        "uniform polar steps had non-uniform v120 output: {step_v120:?}"
    );
}

#[test]
fn radial_gate_with_radius_scales_proportionally() {
    // For pad_radius = Some(385) and detect_area_width = 0, threshold is
    // 0.68 * 385 = 261.8 units.
    assert!(!radial_gate_ok_with_radius(
        385,
        385,
        Some(385),
        TouchSample { x: 385 + 250, y: 385 },
        0
    ));
    assert!(radial_gate_ok_with_radius(
        385,
        385,
        Some(385),
        TouchSample { x: 385 + 270, y: 385 },
        0
    ));
    // detect_area_width = 10 still unlocks the entire pad (threshold = 0).
    assert!(radial_gate_ok_with_radius(
        385,
        385,
        Some(385),
        TouchSample { x: 385, y: 385 },
        10
    ));
}

#[test]
fn step_polar_ignores_samples_near_center_singularity() {
    let mut d = CircularDetector::new();
    // Two points 5 units from center separated by ~37° — without the
    // center-singularity guard this would emit a huge wheel jump.
    assert!(d.push_polar_sample(TouchSample { x: 505, y: 500 }));
    assert!(d.push_polar_sample(TouchSample { x: 504, y: 503 }));
    let delta = d.step_polar(500, 500, 2);
    assert_eq!(delta, WheelDelta::default());
}

#[test]
fn discrete_wheel_has_reversal_hysteresis_at_detent_boundary() {
    let mut d = CircularDetector::new();
    d.on_gesture_start();

    // Advance CW just past the first +PI detent boundary (sensitivity 0 -> 20).
    // At sensitivity 20, 0.16 rad * 20 = 3.2 rad > PI -> emits discrete = -1,
    // accumulator becomes ~ -3.08 rad.
    let s0 = TouchSample { x: 800, y: 500 }; // 0 rad, r = 300
    let theta1 = 0.16_f64;
    let s1 = TouchSample {
        x: 500 + (300.0 * theta1.cos()).round() as i32,
        y: 500 + (300.0 * theta1.sin()).round() as i32,
    };
    assert!(d.push_polar_sample(s0));
    assert!(d.push_polar_sample(s1));
    let forward = d.step_polar(500, 500, 0);
    assert_eq!(forward.discrete, -1);

    // Tiny CCW twitch of -0.01 rad (-0.2 rad scaled) crosses -PI, which used
    // to immediately chatter +1. With hysteresis it must not flip yet.
    let theta2 = 0.15_f64;
    let s2 = TouchSample {
        x: 500 + (300.0 * theta2.cos()).round() as i32,
        y: 500 + (300.0 * theta2.sin()).round() as i32,
    };
    assert!(d.push_polar_sample(s2));
    let twitch = d.step_polar(500, 500, 0);
    assert_eq!(
        twitch.discrete, 0,
        "tiny reversal past detent boundary must not chatter"
    );

    // Genuine CCW reversal past the hysteresis band (-PI - PI/4) does emit +1.
    let theta3 = 0.08_f64;
    let s3 = TouchSample {
        x: 500 + (300.0 * theta3.cos()).round() as i32,
        y: 500 + (300.0 * theta3.sin()).round() as i32,
    };
    assert!(d.push_polar_sample(s3));
    let reversed = d.step_polar(500, 500, 0);
    assert_eq!(reversed.discrete, 1);
}
