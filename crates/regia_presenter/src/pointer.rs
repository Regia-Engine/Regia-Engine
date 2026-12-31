// SPDX-License-Identifier: MPL-2.0
//! The agent pointer's motion: an eased curve from where the pointer rests to the centre of the
//! next target, and the click pulse drawn when it arrives.
//!
//! The path is a cubic Bézier whose two inner control points sit a third and two thirds of the
//! way along the straight line, pushed sideways by a small bulge, so the pointer moves in a
//! shallow arc rather than a ruler-straight line. Progress along the curve follows the cubic
//! ease-in-out curve, so the pointer starts and stops gently.

use egui::{Pos2, Vec2, pos2};

/// Shortest approach, in scaled seconds (a target right under the pointer).
pub const MIN_APPROACH_S: f32 = 0.3;
/// Longest approach, in scaled seconds (a target across a large screen).
pub const MAX_APPROACH_S: f32 = 1.0;
/// Pixels of travel that add one scaled second to the approach.
const PIXELS_PER_SECOND: f32 = 1200.0;
/// The sideways bulge, as a fraction of the travel distance.
const BULGE_FRACTION: f32 = 0.12;
/// The largest sideways bulge in points.
const MAX_BULGE: f32 = 60.0;
/// How long the click pulse ring takes to grow and fade, in scaled seconds.
pub const PULSE_S: f32 = 0.45;
/// The click pulse ring's final radius in points.
pub const PULSE_RADIUS: f32 = 22.0;

/// The cubic ease-in-out curve on `t` in `0..=1`: slow start, fast middle, slow end.
pub fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let u = -2.0 * t + 2.0;
        1.0 - u * u * u / 2.0
    }
}

/// One pointer move from `from` to `to`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerPath {
    /// Where the move starts.
    pub from: Pos2,
    /// Where the move ends (the target's centre).
    pub to: Pos2,
    /// The two inner control points of the cubic Bézier.
    controls: [Pos2; 2],
    /// How long the move takes, in scaled seconds.
    pub duration_s: f32,
}

impl PointerPath {
    /// The move from `from` to `to`; its duration grows with the distance between
    /// [`MIN_APPROACH_S`] and [`MAX_APPROACH_S`].
    pub fn new(from: Pos2, to: Pos2) -> Self {
        let delta = to - from;
        let distance = delta.length();
        let side = if distance > f32::EPSILON {
            Vec2::new(-delta.y, delta.x) / distance
        } else {
            Vec2::ZERO
        };
        let bulge = side * (distance * BULGE_FRACTION).min(MAX_BULGE);
        let controls = [from + delta / 3.0 + bulge, from + delta * (2.0 / 3.0) + bulge];
        let duration_s =
            (MIN_APPROACH_S + distance / PIXELS_PER_SECOND).clamp(MIN_APPROACH_S, MAX_APPROACH_S);
        Self {
            from,
            to,
            controls,
            duration_s,
        }
    }

    /// The pointer position `elapsed_s` scaled seconds into the move; the end point once the
    /// move is over, the start point before it begins.
    pub fn at(&self, elapsed_s: f32) -> Pos2 {
        if self.duration_s <= 0.0 {
            return self.to;
        }
        self.at_progress(elapsed_s / self.duration_s)
    }

    /// The pointer position at `t` in `0..=1` of the move's time, after easing.
    pub fn at_progress(&self, t: f32) -> Pos2 {
        let s = ease_in_out_cubic(t);
        bezier(self.from, self.controls[0], self.controls[1], self.to, s)
    }
}

/// The cubic Bézier through `p0`..`p3` at parameter `s` (Bernstein form).
fn bezier(p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2, s: f32) -> Pos2 {
    let u = 1.0 - s;
    let (b0, b1, b2, b3) = (u * u * u, 3.0 * u * u * s, 3.0 * u * s * s, s * s * s);
    pos2(
        b0 * p0.x + b1 * p1.x + b2 * p2.x + b3 * p3.x,
        b0 * p0.y + b1 * p1.y + b2 * p2.y + b3 * p3.y,
    )
}

/// The click pulse `since_s` scaled seconds after the pointer arrived: the ring radius and its
/// opacity in `0..=1`, or `None` once the pulse has faded (or before it starts).
pub fn pulse(since_s: f32) -> Option<(f32, f32)> {
    if !(0.0..PULSE_S).contains(&since_s) {
        return None;
    }
    let t = since_s / PULSE_S;
    Some((PULSE_RADIUS * (0.35 + 0.65 * t), 1.0 - t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ease_is_monotone_and_pinned_at_the_ends() {
        assert_eq!(ease_in_out_cubic(0.0), 0.0);
        assert_eq!(ease_in_out_cubic(1.0), 1.0);
        assert!((ease_in_out_cubic(0.5) - 0.5).abs() < 1e-6);
        let mut last = 0.0;
        for i in 1..=100 {
            let v = ease_in_out_cubic(i as f32 / 100.0);
            assert!(v >= last, "ease went backwards at {i}");
            last = v;
        }
        // Slow start and slow end: the first and last tenth cover less than a tenth each.
        assert!(ease_in_out_cubic(0.1) < 0.1);
        assert!(ease_in_out_cubic(0.9) > 0.9);
        assert_eq!(ease_in_out_cubic(-1.0), 0.0);
        assert_eq!(ease_in_out_cubic(2.0), 1.0);
    }

    #[test]
    fn path_starts_at_the_pointer_and_ends_on_the_target() {
        let path = PointerPath::new(pos2(10.0, 20.0), pos2(610.0, 420.0));
        assert_eq!(path.at(0.0), path.from);
        assert!((path.at(path.duration_s) - path.to).length() < 1e-3);
        assert!((path.at(path.duration_s + 5.0) - path.to).length() < 1e-3);
        assert_eq!(path.at(-1.0), path.from);
    }

    #[test]
    fn path_closes_in_on_the_target_every_step() {
        let path = PointerPath::new(pos2(0.0, 0.0), pos2(900.0, 300.0));
        let mut last = f32::INFINITY;
        for i in 0..=60 {
            let at = path.at(path.duration_s * i as f32 / 60.0);
            let left = (path.to - at).length();
            assert!(left <= last + 1e-3, "step {i}: {left} > {last}");
            last = left;
        }
    }

    #[test]
    fn path_arcs_off_the_straight_line_by_a_bounded_bulge() {
        let path = PointerPath::new(pos2(0.0, 0.0), pos2(1000.0, 0.0));
        let mid = path.at_progress(0.5);
        assert!((mid.x - 500.0).abs() < 1e-3, "{mid:?}");
        assert!(mid.y.abs() > 1.0 && mid.y.abs() <= MAX_BULGE, "{mid:?}");
    }

    #[test]
    fn approach_time_grows_with_distance_within_bounds() {
        let near = PointerPath::new(pos2(0.0, 0.0), pos2(0.0, 0.0));
        let mid = PointerPath::new(pos2(0.0, 0.0), pos2(600.0, 0.0));
        let far = PointerPath::new(pos2(0.0, 0.0), pos2(5000.0, 0.0));
        assert_eq!(near.duration_s, MIN_APPROACH_S);
        assert!(mid.duration_s > near.duration_s && mid.duration_s < far.duration_s);
        assert_eq!(far.duration_s, MAX_APPROACH_S);
        assert_eq!(near.at(0.1), near.to);
    }

    #[test]
    fn pulse_grows_and_fades_then_ends() {
        let (r0, a0) = pulse(0.0).expect("pulse starts on arrival");
        let (r1, a1) = pulse(PULSE_S * 0.5).expect("pulse midway");
        assert!(r1 > r0 && a1 < a0);
        assert!(pulse(PULSE_S).is_none());
        assert!(pulse(-0.1).is_none());
    }
}
