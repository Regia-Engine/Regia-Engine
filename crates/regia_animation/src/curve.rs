// SPDX-License-Identifier: MIT
// Portions ported from Fyrox (https://github.com/FyroxEngine/Fyrox, commit 0876f67),
// fyrox-math/src/curve.rs. Copyright (c) 2019-present Dmitry Stepanov and Fyrox Engine contributors,
// MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Editable float curves: keys with constant, linear or cubic (Hermite) interpolation.
//!
//! Portions ported from Fyrox (<https://github.com/FyroxEngine/Fyrox>), `fyrox-math/src/curve.rs`,
//! Copyright (c) 2019-present Dmitry Stepanov and Fyrox Engine contributors, MIT licence
//! (full notice in `THIRD_PARTY_NOTICES.md`). Adapted: serde instead of Fyrox's visitor, no
//! per-key UUIDs (keys are addressed by index), and cubic tangents are slopes in value per
//! second scaled by the key span (a standard Hermite segment) instead of Fyrox's
//! value-range scaling. Bounds are measured by sampling instead of the closed-form extrema.
//!
//! The runtime clip format stays linear ([`TrackCurve`]): the authoring layer
//! ([`crate::authoring`]) bakes a [`Curve`] to keys at the clip's sample rate.

use regia_ecs::prelude::{Reflect, ReflectDefault, bevy_reflect};
use serde::{Deserialize, Serialize};

use regia_core::math::det;

use crate::clip::TrackCurve;

/// How the segment that *starts* at a key interpolates towards the next key.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Reflect)]
#[reflect(Default)]
pub enum CurveKeyKind {
    /// Hold the key's value until the next key (step).
    #[default]
    Constant,
    /// Straight line to the next key.
    Linear,
    /// Hermite cubic. Tangents are slopes (value units per second).
    Cubic {
        /// Slope arriving at this key (used by the segment that ends here).
        left_tangent: f32,
        /// Slope leaving this key (used by the segment that starts here).
        right_tangent: f32,
    },
}

impl CurveKeyKind {
    /// A cubic key from tangent angles in radians (the editor's handle angles). The tangent
    /// uses the deterministic kernel so two machines converting the same angles write the same
    /// slope.
    #[must_use]
    pub fn cubic_from_angles(left: f32, right: f32) -> Self {
        Self::Cubic {
            left_tangent: det::tan(left),
            right_tangent: det::tan(right),
        }
    }
}

/// One key: a location (seconds) and a value.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Reflect)]
#[reflect(Default)]
pub struct CurveKey {
    /// Time of the key in seconds.
    pub location: f32,
    /// Value at the key.
    pub value: f32,
    /// Interpolation of the segment starting at this key.
    pub kind: CurveKeyKind,
}

impl CurveKey {
    /// A key.
    #[must_use]
    pub fn new(location: f32, value: f32, kind: CurveKeyKind) -> Self {
        Self {
            location,
            value,
            kind,
        }
    }
}

/// Hermite basis (Hermite 1864; e.g. Foley et al., *Computer Graphics*, § 11.2.1): `p0`, `p1`
/// end values, `m0`, `m1` end derivatives with respect to the normalised parameter `t`.
#[must_use]
pub fn hermite(p0: f32, p1: f32, m0: f32, m1: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    (2.0 * t3 - 3.0 * t2 + 1.0) * p0 + (t3 - 2.0 * t2 + t) * m0 + (-2.0 * t3 + 3.0 * t2) * p1 + (t3 - t2) * m1
}

/// Interpolates the segment `left → right` at normalised `t`; `span` is the segment length in
/// seconds (scales slopes into the normalised parameter).
pub(crate) fn interpolate(left: &CurveKey, right: &CurveKey, t: f32, span: f32) -> f32 {
    match (left.kind, right.kind) {
        (CurveKeyKind::Constant, _) => {
            if t >= 1.0 {
                right.value
            } else {
                left.value
            }
        }
        (CurveKeyKind::Linear, _) => left.value + (right.value - left.value) * t,
        (CurveKeyKind::Cubic { right_tangent, .. }, CurveKeyKind::Cubic { left_tangent, .. }) => hermite(
            left.value,
            right.value,
            right_tangent * span,
            left_tangent * span,
            t,
        ),
        // Cubic into a constant/linear key: the arriving slope is zero (Fyrox's rule).
        (CurveKeyKind::Cubic { right_tangent, .. }, _) => {
            hermite(left.value, right.value, right_tangent * span, 0.0, t)
        }
    }
}

/// What a curve evaluates to before its first key or after its last key (ANI-02, ADR-14432).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash, Reflect)]
#[reflect(Default)]
pub enum CurveExtrapolation {
    /// Hold the first or last key's value.
    #[default]
    Hold,
    /// Continue along the boundary segment's tangent/slope.
    Linear,
    /// Repeat the keyed span `[t0, t1]` periodically.
    Loop,
    /// Repeat the keyed span periodically, offsetting each cycle by `v_last - v_first`.
    LoopWithOffset,
    /// Mirror the keyed span on alternating cycles.
    PingPong,
}

impl CurveExtrapolation {
    /// `true` for [`CurveExtrapolation::Hold`] (the default, omitted on serialization).
    #[must_use]
    pub fn is_hold(&self) -> bool {
        matches!(self, Self::Hold)
    }

    /// Stable lowercase spelling (`hold`, `linear`, `loop`, `loop_with_offset`, `ping_pong`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Linear => "linear",
            Self::Loop => "loop",
            Self::LoopWithOffset => "loop_with_offset",
            Self::PingPong => "ping_pong",
        }
    }

    /// Parses either lowercase or PascalCase spelling.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "hold" | "Hold" => Some(Self::Hold),
            "linear" | "Linear" => Some(Self::Linear),
            "loop" | "Loop" => Some(Self::Loop),
            "loop_with_offset" | "LoopWithOffset" => Some(Self::LoopWithOffset),
            "ping_pong" | "PingPong" => Some(Self::PingPong),
            _ => None,
        }
    }
}

/// The boundary of a keyed curve, as [`extrapolate`] needs it: first and last key times and
/// values, and the slope the curve leaves each end with (0 after a step segment, the secant
/// after a linear one, the key's tangent after a cubic one).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CurveEnds {
    /// Time of the first key.
    pub first_time: f32,
    /// Time of the last key.
    pub last_time: f32,
    /// Value of the first key.
    pub first_value: f32,
    /// Value of the last key.
    pub last_value: f32,
    /// Slope (value per second) the curve has at its first key, used by `Linear` before it.
    pub first_slope: f32,
    /// Slope (value per second) the curve has at its last key, used by `Linear` after it.
    pub last_slope: f32,
}

/// Value of a keyed curve at `t` outside `[ends.first_time, ends.last_time]` under `mode`.
///
/// This is the one extrapolation function every curve kind samples through (curve tables, clip
/// curves and property tracks, sequencer channels and editor curves). `inside` samples the
/// curve at a time inside its keyed range; the repeating modes fold `t` into that range and call
/// it once.
///
/// - `Hold` returns the boundary key's value.
/// - `Linear` continues from the boundary key along its slope.
/// - `Loop` repeats the keyed span; `LoopWithOffset` also adds `n * (last - first)` on the
///   `n`-th repetition (negative before the first key); `PingPong` plays every odd repetition
///   backwards.
///
/// The repetition count and the folded time are computed in f64: an f32 quotient far from the
/// keys rounds to the wrong repetition, and every f32 at or above 2^24 is even, which would
/// freeze ping-pong on one direction. A curve whose span is zero (one key) is constant, as is
/// every mode for a non-finite `t` (the nearer boundary value; NaN gives the first value).
///
/// ```
/// use regia_animation::curve::{CurveEnds, CurveExtrapolation, extrapolate};
///
/// // A ramp from 0 at t = 1 to 2 at t = 3, sampled 0.5 s past its end.
/// let ends = CurveEnds { first_time: 1.0, last_time: 3.0, first_value: 0.0, last_value: 2.0, first_slope: 1.0, last_slope: 1.0 };
/// let ramp = |t: f32| t - 1.0;
/// assert_eq!(extrapolate(3.5, ends, CurveExtrapolation::Hold, ramp), 2.0);
/// assert_eq!(extrapolate(3.5, ends, CurveExtrapolation::Linear, ramp), 2.5);
/// assert_eq!(extrapolate(3.5, ends, CurveExtrapolation::Loop, ramp), 0.5);
/// assert_eq!(extrapolate(3.5, ends, CurveExtrapolation::LoopWithOffset, ramp), 2.5);
/// assert_eq!(extrapolate(3.5, ends, CurveExtrapolation::PingPong, ramp), 1.5);
/// ```
pub fn extrapolate(
    t: f32,
    ends: CurveEnds,
    mode: CurveExtrapolation,
    inside: impl FnOnce(f32) -> f32,
) -> f32 {
    let CurveEnds {
        first_time: t0,
        last_time: t1,
        first_value: v0,
        last_value: v1,
        first_slope,
        last_slope,
    } = ends;
    let before = t.is_nan() || t < t0;
    let boundary = if before { v0 } else { v1 };
    let span = t1 - t0;
    if !t.is_finite() || !span.is_finite() || span <= 0.0 {
        return boundary;
    }
    match mode {
        CurveExtrapolation::Hold => boundary,
        CurveExtrapolation::Linear => {
            if before {
                v0 + first_slope * (t - t0)
            } else {
                v1 + last_slope * (t - t1)
            }
        }
        CurveExtrapolation::Loop | CurveExtrapolation::LoopWithOffset | CurveExtrapolation::PingPong => {
            let offset = f64::from(t) - f64::from(t0);
            let span64 = f64::from(span);
            let loops = (offset / span64).floor();
            let local = (offset - loops * span64).clamp(0.0, span64) as f32;
            match mode {
                CurveExtrapolation::LoopWithOffset => {
                    (f64::from(inside(t0 + local)) + loops * (f64::from(v1) - f64::from(v0))) as f32
                }
                CurveExtrapolation::PingPong if loops.rem_euclid(2.0) == 1.0 => inside(t1 - local),
                _ => inside(t0 + local),
            }
        }
    }
}

/// A named float curve: keys sorted by location.
///
/// Reflected (KI-ED-026): a component field of this type shows the Inspector's curve editor.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Reflect)]
#[reflect(Default)]
pub struct Curve {
    /// Keys, sorted by `location`.
    pub keys: Vec<CurveKey>,
    /// Behavior before the first key (ANI-02; default [`CurveExtrapolation::Hold`]).
    #[serde(default, skip_serializing_if = "CurveExtrapolation::is_hold")]
    pub pre: CurveExtrapolation,
    /// Behavior after the last key (ANI-02; default [`CurveExtrapolation::Hold`]).
    #[serde(default, skip_serializing_if = "CurveExtrapolation::is_hold")]
    pub post: CurveExtrapolation,
}

impl From<Vec<CurveKey>> for Curve {
    fn from(mut keys: Vec<CurveKey>) -> Self {
        for key in &mut keys {
            key.location = finite_location(key.location);
        }
        sort_keys(&mut keys);
        Self {
            keys,
            pre: CurveExtrapolation::Hold,
            post: CurveExtrapolation::Hold,
        }
    }
}

/// A key location the curve can sample around: NaN becomes 0 and an infinity the largest finite
/// value of its sign. A non-finite location made `value_at` return NaN between the last real key
/// and it, which then baked into clip data.
fn finite_location(location: f32) -> f32 {
    if location.is_nan() {
        0.0
    } else {
        location.clamp(f32::MIN, f32::MAX)
    }
}

fn sort_keys(keys: &mut [CurveKey]) {
    keys.sort_by(|a, b| a.location.total_cmp(&b.location));
}

impl Curve {
    /// Whether the curve has no keys.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Inserts a key keeping the order (the total order `From<Vec<CurveKey>>` sorts by); returns
    /// its index. A non-finite location is made finite first, as in `From<Vec<CurveKey>>`: NaN
    /// becomes 0 and an infinity the largest finite value of its sign.
    pub fn add_key(&mut self, mut key: CurveKey) -> usize {
        key.location = finite_location(key.location);
        let pos = self
            .keys
            .partition_point(|k| k.location.total_cmp(&key.location).is_lt());
        self.keys.insert(pos, key);
        pos
    }

    /// Removes the key at `index` (no-op when out of range).
    pub fn remove_key(&mut self, index: usize) -> Option<CurveKey> {
        (index < self.keys.len()).then(|| self.keys.remove(index))
    }

    /// Moves key `index` to `location`/`value`, re-sorting; returns the key's new index. A
    /// non-finite `location` is made finite as in [`add_key`](Self::add_key).
    pub fn move_key(&mut self, index: usize, location: f32, value: f32) -> Option<usize> {
        let mut key = self.remove_key(index)?;
        key.location = location;
        key.value = value;
        Some(self.add_key(key))
    }

    /// Location of the last key (0 for an empty curve).
    #[must_use]
    pub fn max_location(&self) -> f32 {
        self.keys.last().map_or(0.0, |k| k.location)
    }

    /// Value inside `[first.location, last.location]`.
    fn sample_in_range(&self, location: f32) -> f32 {
        let (Some(first), Some(last)) = (self.keys.first(), self.keys.last()) else {
            return 0.0;
        };
        if location <= first.location {
            return first.value;
        }
        if location >= last.location {
            return last.value;
        }
        let end = self.keys.partition_point(|k| k.location <= location);
        let (Some(left), Some(right)) = (self.keys.get(end.saturating_sub(1)), self.keys.get(end)) else {
            return last.value;
        };
        let span = right.location - left.location;
        if span <= 0.0 {
            return right.value;
        }
        interpolate(left, right, (location - left.location) / span, span)
    }

    fn boundary_slopes(&self, kind: impl Fn(usize) -> CurveKeyKind) -> (f32, f32) {
        if self.keys.len() < 2 {
            return (0.0, 0.0);
        }
        let s0 = {
            let a = &self.keys[0];
            let b = &self.keys[1];
            let span = b.location - a.location;
            match kind(0) {
                CurveKeyKind::Constant => 0.0,
                CurveKeyKind::Linear => {
                    if span > 0.0 {
                        (b.value - a.value) / span
                    } else {
                        0.0
                    }
                }
                CurveKeyKind::Cubic { right_tangent, .. } => right_tangent,
            }
        };
        let n = self.keys.len();
        let s1 = {
            let a = &self.keys[n - 2];
            let b = &self.keys[n - 1];
            let span = b.location - a.location;
            match (kind(n - 2), kind(n - 1)) {
                (CurveKeyKind::Constant, _) => 0.0,
                (CurveKeyKind::Linear, _) => {
                    if span > 0.0 {
                        (b.value - a.value) / span
                    } else {
                        0.0
                    }
                }
                (CurveKeyKind::Cubic { .. }, CurveKeyKind::Cubic { left_tangent, .. }) => left_tangent,
                (CurveKeyKind::Cubic { .. }, _) => 0.0,
            }
        };
        (s0, s1)
    }

    /// Value at `location`, applying [`Self::pre`] before the first key and [`Self::post`] after
    /// the last key (default `Hold` clamps to the boundary keys); 0 when empty.
    #[must_use]
    pub fn value_at(&self, location: f32) -> f32 {
        let (Some(first), Some(last)) = (self.keys.first(), self.keys.last()) else {
            return 0.0;
        };
        if location.is_nan() {
            return first.value;
        }
        if location < first.location || location > last.location {
            let mode = if location < first.location {
                self.pre
            } else {
                self.post
            };
            return extrapolate(location, self.ends(), mode, |t| self.sample_in_range(t));
        }
        self.sample_in_range(location)
    }

    /// The boundary keys and slopes [`extrapolate`] continues this curve from (all zero when
    /// empty).
    #[must_use]
    pub fn ends(&self) -> CurveEnds {
        self.ends_with_kinds(|i| self.keys[i].kind)
    }

    /// Resolve just the boundary kinds so authored samples outside the keyed range can
    /// extrapolate without copying the entire curve for each pixel.
    pub(crate) fn ends_with_kinds(&self, kind: impl Fn(usize) -> CurveKeyKind) -> CurveEnds {
        let (Some(first), Some(last)) = (self.keys.first(), self.keys.last()) else {
            return CurveEnds::default();
        };
        let (first_slope, last_slope) = self.boundary_slopes(kind);
        CurveEnds {
            first_time: first.location,
            last_time: last.location,
            first_value: first.value,
            last_value: last.value,
            first_slope,
            last_slope,
        }
    }

    /// `[min_location, min_value, max_location, max_value]`, measured by sampling each segment
    /// (cubic overshoot included). Zero-size for one key; all zero when empty.
    #[must_use]
    pub fn bounds(&self) -> [f32; 4] {
        let (Some(first), Some(last)) = (self.keys.first(), self.keys.last()) else {
            return [0.0; 4];
        };
        let mut lo = first.value;
        let mut hi = first.value;
        for pair in self.keys.windows(2) {
            let span = pair[1].location - pair[0].location;
            for i in 0..=16 {
                let t = i as f32 / 16.0;
                let v = if span > 0.0 {
                    interpolate(&pair[0], &pair[1], t, span)
                } else {
                    pair[1].value
                };
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
        [first.location, lo, last.location, hi]
    }

    /// Bakes the curve to the runtime's linear [`TrackCurve`] at `sample_rate` over
    /// `0..=duration` (keys at the sample grid plus every authored key, so steps and corners
    /// survive). A curve with fewer than two keys bakes to a static value.
    #[must_use]
    pub fn bake(&self, sample_rate: f32, duration: f32) -> TrackCurve<f32> {
        if self.keys.len() < 2 {
            return TrackCurve::Static(self.keys.first().map_or(0.0, |k| k.value));
        }
        let rate = if sample_rate > 0.0 { sample_rate } else { 30.0 };
        // Non-finite or negative spans (a typo in a sidecar) bake over `0..=0` instead of
        // panicking in `clamp` below.
        let end = crate::num::finite_or(duration.max(self.max_location()), 0.0).max(0.0);
        let steps = ((end * rate).ceil() as usize).clamp(1, 1 << 16);
        let mut times: Vec<f32> = (0..=steps).map(|i| (i as f32 / rate).min(end)).collect();
        for key in &self.keys {
            times.push(crate::num::clamp_between(key.location, 0.0, end));
            // Constant segments step: add a sample just before the next key.
            if matches!(key.kind, CurveKeyKind::Constant) {
                let next = self.keys.iter().find(|k| k.location > key.location);
                if let Some(next) = next {
                    times.push((next.location - 1e-4).max(key.location));
                }
            }
        }
        times.sort_by(f32::total_cmp);
        times.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        let values = times.iter().map(|&t| self.value_at(t)).collect();
        TrackCurve::Animated {
            times,
            values,
            exact_rotation: false,
        }
    }

    /// An editable curve from a runtime track (linear keys).
    #[must_use]
    pub fn from_track(track: &TrackCurve<f32>) -> Self {
        match track {
            TrackCurve::Static(v) => Self {
                keys: vec![CurveKey::new(0.0, *v, CurveKeyKind::Linear)],
                pre: CurveExtrapolation::Hold,
                post: CurveExtrapolation::Hold,
            },
            TrackCurve::Animated { times, values, .. } => Self {
                keys: times
                    .iter()
                    .zip(values)
                    .map(|(&t, &v)| CurveKey::new(t, v, CurveKeyKind::Linear))
                    .collect(),
                pre: CurveExtrapolation::Hold,
                post: CurveExtrapolation::Hold,
            },
        }
    }
}

/// One stop of a [`Gradient`]: a time in seconds and a linear RGBA color.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Reflect)]
#[reflect(Default)]
pub struct GradientKey {
    /// Time of the stop in seconds.
    pub time: f32,
    /// Linear RGBA color at the stop.
    pub color: [f32; 4],
}

impl Default for GradientKey {
    fn default() -> Self {
        Self {
            time: 0.0,
            color: [1.0; 4],
        }
    }
}

/// A color gradient: stops sorted by time, linear in RGBA between stops. Reflected (KI-ED-026):
/// a component field of this type shows the Inspector's gradient editor.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Reflect)]
#[reflect(Default)]
pub struct Gradient {
    /// Stops, sorted by `time`.
    pub keys: Vec<GradientKey>,
}

impl From<Vec<GradientKey>> for Gradient {
    /// Sorts the stops by time; a NaN time becomes 0 and an infinity the largest finite value of
    /// its sign (as for [`Curve`]).
    fn from(mut keys: Vec<GradientKey>) -> Self {
        for key in &mut keys {
            key.time = finite_location(key.time);
        }
        keys.sort_by(|a, b| a.time.total_cmp(&b.time));
        Self { keys }
    }
}

impl Gradient {
    /// Whether the gradient has no stops.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The color at `time`: the first or last stop's color outside the stop range, white when
    /// there are no stops, else linear interpolation of the neighboring stops.
    #[must_use]
    pub fn color_at(&self, time: f32) -> [f32; 4] {
        let (Some(first), Some(last)) = (self.keys.first(), self.keys.last()) else {
            return [1.0; 4];
        };
        if time.is_nan() || time <= first.time {
            return first.color;
        }
        if time >= last.time {
            return last.color;
        }
        let next = self.keys.partition_point(|k| k.time <= time);
        let (a, b) = (&self.keys[next - 1], &self.keys[next]);
        let span = b.time - a.time;
        let t = if span > 0.0 { (time - a.time) / span } else { 1.0 };
        std::array::from_fn(|i| a.color[i] + (b.color[i] - a.color[i]) * t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp() -> Curve {
        Curve::from(vec![
            CurveKey::new(1.0, 2.0, CurveKeyKind::Linear),
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
        ])
    }

    /// A key at a non-finite location (an editor slip such as `0.0 / 0.0`) must not make the
    /// curve sample NaN between the last real key and it.
    #[test]
    fn non_finite_key_locations_never_sample_nan() {
        let mut added = ramp();
        added.add_key(CurveKey::new(f32::NAN, 5.0, CurveKeyKind::Linear));
        let mut moved = ramp();
        moved.move_key(0, f32::INFINITY, 1.0);
        let built = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::cubic_from_angles(0.0, 0.0)),
            CurveKey::new(f32::NAN, 1.0, CurveKeyKind::cubic_from_angles(0.0, 0.0)),
            CurveKey::new(1.0, 2.0, CurveKeyKind::cubic_from_angles(0.0, 0.0)),
        ]);
        for curve in [&added, &moved, &built] {
            assert!(
                curve.keys.iter().all(|k| k.location.is_finite()),
                "every key location is finite: {:?}",
                curve.keys
            );
            for x in [-1.0, 0.0, 0.5, 1.0, 2.0, 1e6] {
                assert!(curve.value_at(x).is_finite(), "value_at({x}) on {:?}", curve.keys);
            }
        }
    }

    #[test]
    fn keys_sort_and_sample_exactly_at_keys() {
        let curve = ramp();
        assert_eq!(curve.keys[0].location, 0.0, "sorted on construction");
        assert_eq!(curve.value_at(0.0), 0.0);
        assert_eq!(curve.value_at(1.0), 2.0);
        assert!((curve.value_at(0.25) - 0.5).abs() < 1e-6);
        // Clamped outside.
        assert_eq!(curve.value_at(-3.0), 0.0);
        assert_eq!(curve.value_at(9.0), 2.0);
        assert_eq!(Curve::default().value_at(0.5), 0.0);
    }

    #[test]
    fn constant_keys_step() {
        let curve = Curve::from(vec![
            CurveKey::new(0.0, 1.0, CurveKeyKind::Constant),
            CurveKey::new(1.0, 5.0, CurveKeyKind::Constant),
        ]);
        assert_eq!(curve.value_at(0.99), 1.0);
        assert_eq!(curve.value_at(1.0), 5.0);
    }

    #[test]
    fn cubic_with_matching_slopes_reproduces_a_line() {
        // A Hermite segment whose end slopes equal the chord slope is the chord.
        let slope = 2.0;
        let curve = Curve::from(vec![
            CurveKey::new(
                0.0,
                0.0,
                CurveKeyKind::Cubic {
                    left_tangent: slope,
                    right_tangent: slope,
                },
            ),
            CurveKey::new(
                2.0,
                4.0,
                CurveKeyKind::Cubic {
                    left_tangent: slope,
                    right_tangent: slope,
                },
            ),
        ]);
        for i in 0..=20 {
            let t = i as f32 * 0.1;
            assert!((curve.value_at(t) - slope * t).abs() < 1e-4, "t={t}");
        }
        // Flat tangents ease in and out: the midpoint is the average, the quarter is below the chord.
        let flat = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::cubic_from_angles(0.0, 0.0)),
            CurveKey::new(1.0, 1.0, CurveKeyKind::cubic_from_angles(0.0, 0.0)),
        ]);
        assert!((flat.value_at(0.5) - 0.5).abs() < 1e-5);
        assert!(flat.value_at(0.25) < 0.25);
    }

    #[test]
    fn edit_operations_keep_order() {
        let mut curve = ramp();
        let at = curve.add_key(CurveKey::new(0.5, 7.0, CurveKeyKind::Linear));
        assert_eq!(at, 1);
        let moved = curve.move_key(1, 3.0, 1.0).expect("key exists");
        assert_eq!(moved, 2, "moved past the last key");
        assert_eq!(curve.max_location(), 3.0);
        assert!(curve.remove_key(7).is_none());
        assert_eq!(curve.remove_key(0).map(|k| k.location), Some(0.0));
        assert_eq!(curve.keys.len(), 2);
    }

    #[test]
    fn bounds_include_cubic_overshoot() {
        let curve = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::cubic_from_angles(1.2, 1.2)),
            CurveKey::new(1.0, 0.0, CurveKeyKind::cubic_from_angles(-1.2, -1.2)),
        ]);
        let [x0, lo, x1, hi] = curve.bounds();
        assert_eq!((x0, x1), (0.0, 1.0));
        assert!(hi > 0.3, "overshoot above the keys: {hi}");
        assert!(lo <= 0.0);
    }

    #[test]
    fn bake_matches_the_curve_at_samples_and_keys() {
        let curve = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::cubic_from_angles(0.0, 0.0)),
            CurveKey::new(0.5, 1.0, CurveKeyKind::Constant),
            CurveKey::new(1.0, 0.0, CurveKeyKind::Linear),
        ]);
        let baked = curve.bake(30.0, 1.0);
        match &baked {
            TrackCurve::Animated { times, values, .. } => {
                assert!(times.windows(2).all(|w| w[0] < w[1]), "strictly increasing");
                for (t, v) in times.iter().zip(values) {
                    assert!((curve.value_at(*t) - v).abs() < 1e-6);
                }
            }
            TrackCurve::Static(_) => panic!("two+ keys bake to an animated track"),
        }
        // The step holds right up to the next key.
        assert!((baked.sample(0.99) - 1.0).abs() < 1e-3, "{}", baked.sample(0.99));
        assert!(matches!(Curve::default().bake(30.0, 1.0), TrackCurve::Static(v) if v == 0.0));
        let round = Curve::from_track(&baked);
        assert_eq!(round.keys.len(), baked.key_count());
    }

    /// KI-ED-026: the engine's curve and gradient types are reflected, so a component field can
    /// hold one and the Inspector can draw it.
    #[test]
    fn curve_and_gradient_are_reflected() {
        use regia_ecs::reflect::TypeRegistry;
        let mut registry = TypeRegistry::default();
        registry.register::<Curve>();
        registry.register::<Gradient>();
        for id in [
            std::any::TypeId::of::<Curve>(),
            std::any::TypeId::of::<CurveKey>(),
            std::any::TypeId::of::<CurveKeyKind>(),
            std::any::TypeId::of::<Gradient>(),
            std::any::TypeId::of::<GradientKey>(),
        ] {
            assert!(
                registry.get(id).is_some(),
                "{id:?} is registered with its dependencies"
            );
        }
        assert!(
            registry
                .get(std::any::TypeId::of::<Curve>())
                .is_some_and(|r| r.data::<regia_ecs::prelude::ReflectDefault>().is_some())
        );
    }

    #[test]
    fn a_gradient_samples_linearly_between_sorted_stops() {
        let gradient = Gradient::from(vec![
            GradientKey {
                time: 1.0,
                color: [1.0, 1.0, 1.0, 1.0],
            },
            GradientKey {
                time: 0.0,
                color: [0.0, 0.0, 0.0, 0.0],
            },
        ]);
        assert_eq!(gradient.keys[0].time, 0.0, "sorted");
        assert_eq!(gradient.color_at(-5.0), [0.0; 4]);
        assert_eq!(gradient.color_at(0.5), [0.5; 4]);
        assert_eq!(gradient.color_at(2.0), [1.0; 4]);
        assert_eq!(Gradient::default().color_at(0.3), [1.0; 4], "no stops: white");
        assert!(gradient.color_at(f32::NAN).iter().all(|c| c.is_finite()));
        let nan = Gradient::from(vec![GradientKey {
            time: f32::NAN,
            color: [0.5; 4],
        }]);
        assert_eq!(nan.keys[0].time, 0.0);
    }
}
