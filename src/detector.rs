// Center-relative polar angle circular-scrolling detector.

use std::f64::consts::PI;
use std::ops::AddAssign;

const PI2: f64 = 2.0 * PI;

/// Early circular-intent threshold. The old Windows-faithful π/12 (15°)
/// gate leaked a visibly long pointer movement before capture; π/24 (7.5°)
/// is paired with the FSM's curvature and tangential-motion checks.
pub const TRIGGER_ANGLE: f64 = PI / 24.0;
pub const NOISE_REJECT_ANGLE: f64 = PI / 4.0;
pub const ZONE_RADIANS: f64 = PI / 8.0;
/// Minimum squared distance from touchpad center for `step_polar` (20 units).
/// Guards against the `atan2(0, 0)` singularity where tiny jitter near the
/// center causes huge angular jumps.
pub const POLAR_MIN_RADIUS_SQ: i64 = 400;
/// Reversal hysteresis for legacy discrete (`REL_WHEEL`) ticks (1/8 detent).
/// Prevents boundary chatter when reversing slightly after a notch.
const DISCRETE_HYSTERESIS: f64 = PI / 4.0;
pub const SENSITIVITY_TABLE: [i32; 7] = [5, 7, 10, 14, 20, 28, 40];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchSample {
    pub x: i32,
    pub y: i32,
}

/// One logical wheel update in both Linux representations.
///
/// `v120` is the high-resolution delta where 120 units equal one detent.
/// `discrete` is the legacy whole-detent approximation. Consumers choose
/// one stream; they must not add the two values together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WheelDelta {
    pub v120: i32,
    pub discrete: i32,
}

impl WheelDelta {
    pub fn is_zero(self) -> bool {
        self.v120 == 0 && self.discrete == 0
    }

    pub fn reversed(self) -> Self {
        Self {
            v120: -self.v120,
            discrete: -self.discrete,
        }
    }
}

impl AddAssign for WheelDelta {
    fn add_assign(&mut self, rhs: Self) {
        self.v120 += rhs.v120;
        self.discrete += rhs.discrete;
    }
}

pub struct CircularDetector {
    prev_stored: Option<TouchSample>,
    last_stored: Option<TouchSample>,
    accumulator: f64,
    v120_remainder: f64,
    /// Direction of the last emitted discrete tick (`-1`, `0`, or `+1`) for
    /// reversal hysteresis.
    last_discrete_dir: i8,
}

impl Default for CircularDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl CircularDetector {
    pub fn new() -> Self {
        Self {
            prev_stored: None,
            last_stored: None,
            accumulator: 0.0,
            v120_remainder: 0.0,
            last_discrete_dir: 0,
        }
    }

    pub fn on_gesture_start(&mut self) {
        self.prev_stored = None;
        self.last_stored = None;
        self.accumulator = 0.0;
        self.v120_remainder = 0.0;
        self.last_discrete_dir = 0;
    }

    /// Push a sample for direct polar angle integration ([`Self::step_polar`]).
    ///
    /// Polar angle integration is an exact telescoping sum and does not suffer
    /// from window dilution. Filtering only stationary / 1-unit jitter
    /// (`dx² + dy² <= 1`) lets high-resolution wheel updates stream at the
    /// touchpad's native ~125Hz report rate instead of lumping frames into
    /// low-frequency steps.
    pub fn push_polar_sample(&mut self, s: TouchSample) -> bool {
        if let Some(prev) = self.last_stored {
            let dx = (s.x - prev.x) as i64;
            let dy = (s.y - prev.y) as i64;
            if dx * dx + dy * dy <= 1 {
                return false;
            }
            self.prev_stored = Some(prev);
        }
        self.last_stored = Some(s);
        true
    }

    /// Direct center-relative polar angle integration ($\Delta\theta$).
    ///
    /// Integrates the exact angular displacement around `(center_x, center_y)`
    /// between the previous and current stored samples:
    /// - No startup amplification while a moving-average window fills.
    /// - No "ghost momentum" when decelerating from a fast sweep to slow
    ///   micro-adjustments, and no history dilution on quick flicks.
    /// - Orthogonal to radial finger wobble.
    pub fn step_polar(
        &mut self,
        center_x: i32,
        center_y: i32,
        scroll_speed_adjust: i32,
    ) -> WheelDelta {
        let (Some(prev), Some(current)) = (self.prev_stored, self.last_stored) else {
            return WheelDelta::default();
        };
        let prev_dx = (prev.x - center_x) as i64;
        let prev_dy = (prev.y - center_y) as i64;
        let cur_dx = (current.x - center_x) as i64;
        let cur_dy = (current.y - center_y) as i64;
        if prev_dx * prev_dx + prev_dy * prev_dy < POLAR_MIN_RADIUS_SQ
            || cur_dx * cur_dx + cur_dy * cur_dy < POLAR_MIN_RADIUS_SQ
        {
            return WheelDelta::default();
        }

        let d_theta = engagement_swept_angle(center_x, center_y, prev, current);
        if d_theta.abs() > NOISE_REJECT_ANGLE {
            return WheelDelta::default();
        }

        let idx = (scroll_speed_adjust.clamp(-4, 2) + 4) as usize;
        let sensitivity = SENSITIVITY_TABLE[idx] as f64;
        let curvature_delta = sensitivity * d_theta;
        let exact_v120 = self.v120_remainder - curvature_delta * (120.0 / PI2);
        let v120 = exact_v120.round() as i32;
        self.v120_remainder = exact_v120 - v120 as f64;

        let ticks = self.drain_discrete_ticks(curvature_delta);
        WheelDelta {
            v120,
            discrete: ticks,
        }
    }

    fn drain_discrete_ticks(&mut self, curvature_delta: f64) -> i32 {
        let mut ticks: i32 = 0;
        self.accumulator += curvature_delta;
        loop {
            let pos_thresh = if self.last_discrete_dir > 0 {
                PI + DISCRETE_HYSTERESIS
            } else {
                PI
            };
            let neg_thresh = if self.last_discrete_dir < 0 {
                -(PI + DISCRETE_HYSTERESIS)
            } else {
                -PI
            };
            if self.accumulator > pos_thresh {
                self.accumulator -= PI2;
                ticks -= 1;
                self.last_discrete_dir = -1;
            } else if self.accumulator < neg_thresh {
                self.accumulator += PI2;
                ticks += 1;
                self.last_discrete_dir = 1;
            } else {
                break;
            }
        }
        ticks
    }

    /// Test-only setter. Visible to integration tests under `tests/`.
    #[doc(hidden)]
    pub fn set_accumulator_for_test(&mut self, v: f64) {
        self.accumulator = v;
    }
}

/// Engagement gate — state 3 → state 4 transition test. Center-relative
/// atan2 sweep from the engagement-start point to the current sample,
/// with symmetric ±2π wrap, matching the form used throughout the daemon.
pub fn engagement_swept_angle(
    center_x: i32,
    center_y: i32,
    engage_start: TouchSample,
    current: TouchSample,
) -> f64 {
    let ax = (engage_start.x - center_x) as f64;
    let ay = (engage_start.y - center_y) as f64;
    let bx = (current.x - center_x) as f64;
    let by = (current.y - center_y) as f64;
    let mut d = by.atan2(bx) - ay.atan2(ax);
    if d > PI {
        d -= PI2;
    }
    if d < -PI {
        d += PI2;
    }
    d
}

/// Radial gate from FUN_140005a00 line 31 and FUN_1400046a0 lines 129/187.
/// Returns true if the centered sample is in the outer ring (i.e., outside
/// the inner dead-zone radius).
pub fn radial_gate_ok(
    center_x: i32,
    center_y: i32,
    s: TouchSample,
    detect_area_width: i32,
) -> bool {
    radial_gate_ok_with_radius(center_x, center_y, None, s, detect_area_width)
}

/// Radial gate that scales the outer-ring threshold to the touchpad's
/// physical radius when known (`pad_radius = Some(r)`), or falls back to
/// the fixed 200-unit formula when `None`.
///
/// With a known hardware radius `r`, `detect_area_width = 0` reserves the
/// inner 68% of the radius (`r_min = 0.68 * r`) for zero-latency pointer
/// and multi-touch input, leaving the outer 32% bezel ring for circular
/// scrolling. Raising `detect_area_width` toward 10 linearly shrinks the
/// inner dead zone down to 0 (whole pad active).
pub fn radial_gate_ok_with_radius(
    center_x: i32,
    center_y: i32,
    pad_radius: Option<i32>,
    s: TouchSample,
    detect_area_width: i32,
) -> bool {
    let dx = (s.x - center_x) as i64;
    let dy = (s.y - center_y) as i64;
    let r2 = dx * dx + dy * dy;
    let w = (10 - detect_area_width.clamp(0, 10)) as i64;
    if let Some(radius) = pad_radius {
        let min_r = (radius.max(1) as f64) * 0.68 * (w as f64 / 10.0);
        r2 >= (min_r * min_r).round() as i64
    } else {
        r2 >= (w * w) * 400
    }
}

/// Horizontal-arc test (FUN_140005a00 lines 65-74). Returns true if the
/// centered sample's atan2 lies within the configured wedge. Wraparound
/// (`start > end`) is handled by splitting the test. Caller guarantees
/// `horizontal_enable = true`; this function MUST NOT be called when
/// horizontal scrolling is disabled because vertical scrolling is never
/// angle-gated.
pub fn within_horizontal_arc(
    center_x: i32,
    center_y: i32,
    s: TouchSample,
    horizontal_start: i32,
    horizontal_end: i32,
) -> bool {
    let dx = (s.x - center_x) as f64;
    let dy = (s.y - center_y) as f64;
    let mut theta = dy.atan2(dx);
    if theta < 0.0 {
        theta += PI2;
    }
    let start = horizontal_start as f64 * ZONE_RADIANS;
    let end = horizontal_end as f64 * ZONE_RADIANS;
    if start <= end {
        theta >= start && theta <= end
    } else {
        // Wedge wraps across 2π.
        theta >= start || theta <= end
    }
}
