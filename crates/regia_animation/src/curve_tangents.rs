// SPDX-License-Identifier: MIT AND Apache-2.0
// Portions ported from Godot Engine (https://github.com/godotengine/godot), MIT licence,
// and from bevy_lookup_curve (https://github.com/villor/bevy_lookup_curve), Apache-2.0 licence.
//
// Godot Engine: Copyright (c) 2014-present Godot Engine contributors.
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur.
// bevy_lookup_curve: Copyright (c) bevy_lookup_curve contributors.
//
// The automatic tangent is (v_next - v_prev) / (t_next - t_prev), with an endpoint's missing
// neighbor clamped to the key itself (Godot `bezier_track_calculate_handles`, auto set).
// A local extremum flattens that slope. Weighted cubics solve the Bezier parameter with
// Newton iteration (bevy_lookup_curve `weighted_cubic_interp`: 20 steps, error 1e-5) and
// fall back to a 10-step binary search (Godot `bezier_track_interpolate`) when the
// horizontal derivative is tiny. A weight of 1/3 is the unweighted Hermite segment.
//! Tangent modes and weighted Bezier handles for `.animedit.ron` curves.
//!
//! The runtime clip stays a linear [`crate::clip::TrackCurve`]. These types live on the
//! authoring sidecar ([`crate::authoring::EditCurve`]) and are baked through
//! [`bake_authored`]. An empty handle list means each key follows its [`CurveKeyKind`].

use serde::{Deserialize, Serialize};

use crate::clip::TrackCurve;
use crate::curve::{Curve, CurveKey, CurveKeyKind, extrapolate, interpolate};

/// Weight of an unweighted handle: one third of the key span, the Hermite control offset.
pub const UNWEIGHTED_TANGENT_WEIGHT: f32 = 1.0 / 3.0;

/// Newton steps for a weighted cubic (bevy_lookup_curve's default).
const NEWTON_ITERS: u8 = 20;
/// Newton stops when the horizontal error is at most this (bevy_lookup_curve's default).
const NEWTON_ERROR: f32 = 1e-5;
/// Binary-search steps when Newton's horizontal derivative is tiny (Godot's interpolator).
const BINARY_STEPS: u8 = 10;
/// `|dx/du|` below this abandons Newton for the binary search.
const TINY_SLOPE: f32 = 1e-8;

/// How a key's tangents are kept while the user edits them.
///
/// Evaluation of [`TangentMode::Free`], [`TangentMode::Aligned`] and [`TangentMode::Broken`]
/// uses the slopes stored on the key. The modes differ when a handle is dragged: aligned
/// writes one slope to both sides, broken and free write one side. [`TangentMode::Free`]
/// also leaves the two weights independent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TangentMode {
    /// Slope from the previous and next key.
    Auto,
    /// [`Auto`](Self::Auto), flattened to 0 at an interior local extremum.
    AutoClamped,
    /// Straight line to the next key.
    #[default]
    Linear,
    /// Hold the key's value until the next key.
    Constant,
    /// Each side's slope and weight move on their own.
    Free,
    /// Both sides share one slope.
    Aligned,
    /// The two sides keep different slopes.
    Broken,
}

impl TangentMode {
    /// Stable lowercase spelling.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::AutoClamped => "auto_clamped",
            Self::Linear => "linear",
            Self::Constant => "constant",
            Self::Free => "free",
            Self::Aligned => "aligned",
            Self::Broken => "broken",
        }
    }

    /// Parses the spelling from [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "auto" => Self::Auto,
            "auto_clamped" => Self::AutoClamped,
            "linear" => Self::Linear,
            "constant" => Self::Constant,
            "free" => Self::Free,
            "aligned" => Self::Aligned,
            "broken" => Self::Broken,
            _ => return None,
        })
    }
}

/// Tangent mode and handle weights of one key.
///
/// Weights are fractions of the span to the neighboring key, in `0..=1`. [`UNWEIGHTED_TANGENT_WEIGHT`]
/// is the Hermite handle. A weight of 0 puts the control on the key.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CurveKeyHandles {
    /// How the tangents behave while they are edited.
    pub mode: TangentMode,
    /// Incoming handle weight (the segment that ends at this key).
    #[serde(default = "unweighted_weight", deserialize_with = "de_weight")]
    pub left_weight: f32,
    /// Outgoing handle weight (the segment that starts at this key).
    #[serde(default = "unweighted_weight", deserialize_with = "de_weight")]
    pub right_weight: f32,
}

fn unweighted_weight() -> f32 {
    UNWEIGHTED_TANGENT_WEIGHT
}

/// A decimal that landed next to 1/3 is the unweighted handle, so a save/load keeps the Hermite path.
fn canonicalize_unweighted(weight: f32) -> f32 {
    if (weight - UNWEIGHTED_TANGENT_WEIGHT).abs() <= 1.0e-6 {
        UNWEIGHTED_TANGENT_WEIGHT
    } else {
        weight
    }
}

fn de_weight<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let weight = f32::deserialize(deserializer)?;
    Ok(canonicalize_unweighted(sanitize_weight(weight)))
}

impl Default for CurveKeyHandles {
    fn default() -> Self {
        Self {
            mode: TangentMode::Linear,
            left_weight: UNWEIGHTED_TANGENT_WEIGHT,
            right_weight: UNWEIGHTED_TANGENT_WEIGHT,
        }
    }
}

impl CurveKeyHandles {
    /// A handle of `mode` with unweighted (Hermite) weights.
    #[must_use]
    pub fn new(mode: TangentMode) -> Self {
        Self {
            mode,
            left_weight: UNWEIGHTED_TANGENT_WEIGHT,
            right_weight: UNWEIGHTED_TANGENT_WEIGHT,
        }
    }
}

/// A stored weight the evaluator can use: non-finite becomes [`UNWEIGHTED_TANGENT_WEIGHT`],
/// and a finite weight is clamped into `0..=1` (0 stays 0).
#[must_use]
pub fn sanitize_weight(weight: f32) -> f32 {
    if weight.is_finite() {
        weight.clamp(0.0, 1.0)
    } else {
        UNWEIGHTED_TANGENT_WEIGHT
    }
}

fn weights_unweighted(handles: &[CurveKeyHandles]) -> bool {
    handles
        .iter()
        .all(|h| h.left_weight == UNWEIGHTED_TANGENT_WEIGHT && h.right_weight == UNWEIGHTED_TANGENT_WEIGHT)
}

/// Automatic slope at `index`: `(v_next - v_prev) / (t_next - t_prev)`.
///
/// The neighbor past either end is the key itself. A zero or non-finite span returns 0.
#[must_use]
pub fn auto_slope(keys: &[CurveKey], index: usize) -> f32 {
    let Some(key) = keys.get(index) else {
        return 0.0;
    };
    let prev = index.saturating_sub(1);
    let next = (index + 1).min(keys.len().saturating_sub(1));
    let dt = keys[next].location - keys[prev].location;
    let dv = keys[next].value - keys[prev].value;
    if dt == 0.0 || !dt.is_finite() || !dv.is_finite() || !key.value.is_finite() {
        0.0
    } else {
        dv / dt
    }
}

/// [`auto_slope`], or 0 when an interior key is a local extremum.
///
/// An extremum is `(v - prev) * (v - next) > 0`: both neighbors lie strictly on the same side
/// of the key. Endpoints are never flattened.
#[must_use]
pub fn clamped_slope(keys: &[CurveKey], index: usize) -> f32 {
    let auto = auto_slope(keys, index);
    if index == 0 || index + 1 >= keys.len() {
        return auto;
    }
    let v = keys[index].value;
    let left = v - keys[index - 1].value;
    let right = v - keys[index + 1].value;
    if left.is_finite() && right.is_finite() && left * right > 0.0 {
        0.0
    } else {
        auto
    }
}

/// The [`CurveKeyKind`] `handles[index]` evaluates as.
///
/// [`TangentMode::Auto`] and [`TangentMode::AutoClamped`] recompute the slope from the key
/// values. The other cubic modes keep the slopes stored on the key (0 when the key is not cubic).
#[must_use]
pub fn resolved_kind(keys: &[CurveKey], handles: &[CurveKeyHandles], index: usize) -> CurveKeyKind {
    let Some(key) = keys.get(index) else {
        return CurveKeyKind::Linear;
    };
    let Some(handle) = handles.get(index) else {
        return key.kind;
    };
    match handle.mode {
        TangentMode::Linear => CurveKeyKind::Linear,
        TangentMode::Constant => CurveKeyKind::Constant,
        TangentMode::Auto => {
            let slope = auto_slope(keys, index);
            CurveKeyKind::Cubic {
                left_tangent: slope,
                right_tangent: slope,
            }
        }
        TangentMode::AutoClamped => {
            let slope = clamped_slope(keys, index);
            CurveKeyKind::Cubic {
                left_tangent: slope,
                right_tangent: slope,
            }
        }
        TangentMode::Free | TangentMode::Aligned | TangentMode::Broken => match key.kind {
            CurveKeyKind::Cubic {
                left_tangent,
                right_tangent,
            } => CurveKeyKind::Cubic {
                left_tangent,
                right_tangent,
            },
            _ => CurveKeyKind::Cubic {
                left_tangent: 0.0,
                right_tangent: 0.0,
            },
        },
    }
}

/// A copy of `curve` whose key kinds are [`resolved_kind`].
///
/// A handle list of the wrong length leaves the kinds unchanged.
#[must_use]
pub fn with_resolved_kinds(curve: &Curve, handles: &[CurveKeyHandles]) -> Curve {
    let mut out = curve.clone();
    if handles.len() != curve.keys.len() {
        return out;
    }
    for (index, key) in out.keys.iter_mut().enumerate() {
        key.kind = resolved_kind(&curve.keys, handles, index);
    }
    out
}

/// The handle a key's stored kind implies, with unweighted weights.
///
/// Linear and constant stay those modes. A cubic whose slopes equal the clamped formula, and
/// that formula is not the plain automatic slope, is [`TangentMode::AutoClamped`]. Slopes equal
/// to the automatic slope are [`TangentMode::Auto`]. Any other equal pair is
/// [`TangentMode::Aligned`]; an unequal pair is [`TangentMode::Broken`]. This never returns
/// [`TangentMode::Free`] (a NaN fails equality, so a non-finite pair is broken).
#[must_use]
pub fn infer_handle(keys: &[CurveKey], index: usize) -> CurveKeyHandles {
    let mode = match keys.get(index).map(|k| k.kind) {
        Some(CurveKeyKind::Linear) | None => TangentMode::Linear,
        Some(CurveKeyKind::Constant) => TangentMode::Constant,
        Some(CurveKeyKind::Cubic {
            left_tangent,
            right_tangent,
        }) => {
            let auto = auto_slope(keys, index);
            let clamped = clamped_slope(keys, index);
            if left_tangent == clamped && right_tangent == clamped && clamped != auto {
                TangentMode::AutoClamped
            } else if left_tangent == auto && right_tangent == auto {
                TangentMode::Auto
            } else if left_tangent == right_tangent {
                TangentMode::Aligned
            } else {
                TangentMode::Broken
            }
        }
    };
    CurveKeyHandles::new(mode)
}

/// [`infer_handle`] for every key.
#[must_use]
pub fn infer_handles(curve: &Curve) -> Vec<CurveKeyHandles> {
    (0..curve.keys.len())
        .map(|i| infer_handle(&curve.keys, i))
        .collect()
}

/// Value at `location`, using the two bracketing keys and their authored handles.
///
/// Empty or mismatched handles use [`Curve::value_at`]. Unweighted segments use the same
/// interpolation as the runtime curve. Only a cubic with a non-default weight needs the
/// Bezier parameter solve. Extrapolation uses the resolved boundary slopes.
#[must_use]
pub fn value_at_authored(curve: &Curve, handles: &[CurveKeyHandles], location: f32) -> f32 {
    if handles.len() != curve.keys.len() {
        return curve.value_at(location);
    }
    let Some(first) = curve.keys.first() else {
        return 0.0;
    };
    let Some(last) = curve.keys.last() else {
        return 0.0;
    };
    if location.is_nan() {
        return first.value;
    }
    if location < first.location || location > last.location {
        let ends = curve.ends_with_kinds(|i| resolved_kind(&curve.keys, handles, i));
        let mode = if location < first.location {
            curve.pre
        } else {
            curve.post
        };
        return extrapolate(location, ends, mode, |t| sample_inside(curve, handles, t));
    }
    sample_inside(curve, handles, location)
}

/// Bakes `curve` to the runtime's linear track.
///
/// Same delegation as [`value_at_authored`]: identical resolved keys call [`Curve::bake`], so a
/// curve migrated from a version without handles bakes to the same bits. Weighted curves sample
/// [`value_at_authored`] on the same time grid [`Curve::bake`] uses, including the extra sample
/// before a constant key.
#[must_use]
pub fn bake_authored(
    curve: &Curve,
    handles: &[CurveKeyHandles],
    sample_rate: f32,
    duration: f32,
) -> TrackCurve<f32> {
    if curve.keys.len() < 2 || handles.len() != curve.keys.len() {
        return curve.bake(sample_rate, duration);
    }
    if weights_unweighted(handles) {
        let resolved = with_resolved_kinds(curve, handles);
        if resolved.keys == curve.keys {
            return curve.bake(sample_rate, duration);
        }
        return resolved.bake(sample_rate, duration);
    }
    let resolved = with_resolved_kinds(curve, handles);
    let times = sample_times(&resolved, sample_rate, duration);
    let values = times
        .iter()
        .map(|&t| value_at_authored(curve, handles, t))
        .collect();
    TrackCurve::Animated {
        times,
        values,
        exact_rotation: false,
    }
}

/// Removes 360-degree (or `period`) jumps from a sequence of samples.
///
/// Sample 0 is kept. Each later sample moves by whole periods until its step from the previous
/// output lies in `(-period/2, period/2]`: a step of `period/2` stays, and a step of `-period/2`
/// becomes `+period/2`. A non-positive or non-finite period, or a non-finite sample, leaves
/// that sample unchanged.
pub fn euler_filter_values(values: &mut [f32], period: f32) {
    if values.len() < 2 || !period.is_finite() || period <= 0.0 {
        return;
    }
    let half = period * 0.5;
    let mut prev = values[0];
    if !prev.is_finite() {
        return;
    }
    for value in values.iter_mut().skip(1) {
        if !value.is_finite() {
            prev = *value;
            continue;
        }
        let delta = unwrap_delta(*value - prev, period, half);
        let out = prev + delta;
        if out.is_finite() {
            *value = out;
            prev = out;
        } else {
            prev = *value;
        }
    }
}

/// [`euler_filter_values`] on a curve's key values, in key order. Returns whether a value changed.
pub fn euler_filter_curve(curve: &mut Curve, period: f32) -> bool {
    let mut values: Vec<f32> = curve.keys.iter().map(|k| k.value).collect();
    euler_filter_values(&mut values, period);
    let mut changed = false;
    for (key, value) in curve.keys.iter_mut().zip(values) {
        if key.value != value {
            changed = true;
            key.value = value;
        }
    }
    changed
}

/// Point on the weighted cubic at parameter `u` in `0..=1`.
///
/// `start` and `end` are `(x, y)`. `weights` is `(outgoing, incoming)`. Controls are
/// `(x0, y0)`, `(x0 + w_out * dx, y0 + w_out * out_slope * dx)`,
/// `(x1 - w_in * dx, y1 - w_in * in_slope * dx)`, `(x1, y1)`, with `dx = x1 - x0`.
#[must_use]
pub fn weighted_bezier_at_u(
    start: (f32, f32),
    end: (f32, f32),
    out_slope: f32,
    in_slope: f32,
    weights: (f32, f32),
    u: f32,
) -> (f32, f32) {
    let (x0, y0) = start;
    let (x1, y1) = end;
    let (w_out, w_in) = weights;
    let dx = x1 - x0;
    let c1x = x0 + w_out * dx;
    let c1y = y0 + w_out * out_slope * dx;
    let c2x = x1 - w_in * dx;
    let c2y = y1 - w_in * in_slope * dx;
    (bezier(x0, c1x, c2x, x1, u), bezier(y0, c1y, c2y, y1, u))
}

fn unwrap_delta(delta: f32, period: f32, half: f32) -> f32 {
    if !delta.is_finite() {
        return delta;
    }
    if delta > half {
        let n = ((delta - half) / period).ceil();
        if n.is_finite() { delta - n * period } else { delta }
    } else if delta <= -half {
        let n = ((-delta - half) / period).floor() + 1.0;
        if n.is_finite() { delta + n * period } else { delta }
    } else {
        delta
    }
}

fn sample_inside(curve: &Curve, handles: &[CurveKeyHandles], location: f32) -> f32 {
    let keys = &curve.keys;
    let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
        return 0.0;
    };
    if location <= first.location {
        return first.value;
    }
    if location >= last.location {
        return last.value;
    }
    let end = keys.partition_point(|k| k.location <= location);
    let left_i = end.saturating_sub(1);
    let Some(right) = keys.get(end) else {
        return last.value;
    };
    let left = &keys[left_i];
    let span = right.location - left.location;
    if span <= 0.0 {
        return right.value;
    }
    let resolved_left = resolved_kind(keys, handles, left_i);
    let resolved_right = resolved_kind(keys, handles, end);
    let w_out = handles[left_i].right_weight;
    let w_in = handles[end].left_weight;
    let cubic = matches!(resolved_left, CurveKeyKind::Cubic { .. });
    let weighted = cubic && (w_out != UNWEIGHTED_TANGENT_WEIGHT || w_in != UNWEIGHTED_TANGENT_WEIGHT);
    if !weighted {
        return segment_value(left, resolved_left, right, resolved_right, location);
    }
    let out_slope = match resolved_left {
        CurveKeyKind::Cubic { right_tangent, .. } => right_tangent,
        _ => 0.0,
    };
    let in_slope = match resolved_right {
        CurveKeyKind::Cubic { left_tangent, .. } => left_tangent,
        _ => 0.0,
    };
    let dx = span;
    y_at_x(
        &CubicControls {
            x0: left.location,
            c1x: left.location + w_out * dx,
            c2x: right.location - w_in * dx,
            x1: right.location,
            y0: left.value,
            c1y: left.value + w_out * out_slope * dx,
            c2y: right.value - w_in * in_slope * dx,
            y1: right.value,
        },
        location,
    )
}

fn segment_value(
    left: &CurveKey,
    left_kind: CurveKeyKind,
    right: &CurveKey,
    right_kind: CurveKeyKind,
    location: f32,
) -> f32 {
    let span = right.location - left.location;
    interpolate(
        &CurveKey {
            kind: left_kind,
            ..*left
        },
        &CurveKey {
            kind: right_kind,
            ..*right
        },
        (location - left.location) / span,
        span,
    )
}

/// Cubic Bezier controls of one weighted segment, already expanded from slopes and weights.
struct CubicControls {
    x0: f32,
    c1x: f32,
    c2x: f32,
    x1: f32,
    y0: f32,
    c1y: f32,
    c2y: f32,
    y1: f32,
}

fn y_at_x(c: &CubicControls, x: f32) -> f32 {
    let dx = c.x1 - c.x0;
    let mut u = if dx.abs() > 0.0 {
        ((x - c.x0) / dx).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut newton_ok = true;
    for _ in 0..NEWTON_ITERS {
        let px = bezier(c.x0, c.c1x, c.c2x, c.x1, u);
        let err = px - x;
        if err.abs() <= NEWTON_ERROR {
            return bezier(c.y0, c.c1y, c.c2y, c.y1, u);
        }
        let slope = bezier_deriv(c.x0, c.c1x, c.c2x, c.x1, u);
        if slope.abs() < TINY_SLOPE {
            newton_ok = false;
            break;
        }
        let next = u - err / slope;
        if !next.is_finite() {
            newton_ok = false;
            break;
        }
        u = next.clamp(0.0, 1.0);
    }
    if newton_ok && (bezier(c.x0, c.c1x, c.c2x, c.x1, u) - x).abs() <= NEWTON_ERROR {
        return bezier(c.y0, c.c1y, c.c2y, c.y1, u);
    }
    binary_search_y(c, x)
}

fn binary_search_y(c: &CubicControls, x: f32) -> f32 {
    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..BINARY_STEPS {
        let middle = (low + high) * 0.5;
        if bezier(c.x0, c.c1x, c.c2x, c.x1, middle) < x {
            low = middle;
        } else {
            high = middle;
        }
    }
    let low_x = bezier(c.x0, c.c1x, c.c2x, c.x1, low);
    let high_x = bezier(c.x0, c.c1x, c.c2x, c.x1, high);
    let low_y = bezier(c.y0, c.c1y, c.c2y, c.y1, low);
    let high_y = bezier(c.y0, c.c1y, c.c2y, c.y1, high);
    let span = high_x - low_x;
    let blend = if span.abs() < TINY_SLOPE {
        0.0
    } else {
        (x - low_x) / span
    };
    low_y + (high_y - low_y) * blend.clamp(0.0, 1.0)
}

fn bezier(p0: f32, p1: f32, p2: f32, p3: f32, u: f32) -> f32 {
    let o = 1.0 - u;
    o * o * o * p0 + 3.0 * o * o * u * p1 + 3.0 * o * u * u * p2 + u * u * u * p3
}

fn bezier_deriv(p0: f32, p1: f32, p2: f32, p3: f32, u: f32) -> f32 {
    let o = 1.0 - u;
    3.0 * o * o * (p1 - p0) + 6.0 * o * u * (p2 - p1) + 3.0 * u * u * (p3 - p2)
}

fn sample_times(curve: &Curve, sample_rate: f32, duration: f32) -> Vec<f32> {
    let rate = if sample_rate > 0.0 { sample_rate } else { 30.0 };
    let end = crate::num::finite_or(duration.max(curve.max_location()), 0.0).max(0.0);
    let steps = ((end * rate).ceil() as usize).clamp(1, 1 << 16);
    let mut times: Vec<f32> = (0..=steps).map(|i| (i as f32 / rate).min(end)).collect();
    for key in &curve.keys {
        times.push(crate::num::clamp_between(key.location, 0.0, end));
        if matches!(key.kind, CurveKeyKind::Constant)
            && let Some(next) = curve.keys.iter().find(|k| k.location > key.location)
        {
            times.push((next.location - 1e-4).max(key.location));
        }
    }
    times.sort_by(f32::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    times
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::CurveExtrapolation;

    fn curve_of(keys: Vec<CurveKey>) -> Curve {
        Curve::from(keys)
    }

    #[test]
    fn linear_and_constant_match_known_samples() {
        let linear = curve_of(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(2.0, 4.0, CurveKeyKind::Linear),
        ]);
        let linear_h = vec![CurveKeyHandles::new(TangentMode::Linear); 2];
        assert_eq!(value_at_authored(&linear, &linear_h, 1.0), 2.0);

        let step = curve_of(vec![
            CurveKey::new(0.0, 5.0, CurveKeyKind::Constant),
            CurveKey::new(1.0, 9.0, CurveKeyKind::Linear),
        ]);
        let step_h = vec![
            CurveKeyHandles::new(TangentMode::Constant),
            CurveKeyHandles::new(TangentMode::Linear),
        ];
        assert_eq!(value_at_authored(&step, &step_h, 0.5), 5.0);
    }

    #[test]
    fn auto_and_clamped_slopes_and_samples_are_known() {
        let hill = curve_of(vec![
            CurveKey::new(
                0.0,
                0.0,
                CurveKeyKind::Cubic {
                    left_tangent: 0.0,
                    right_tangent: 0.0,
                },
            ),
            CurveKey::new(
                1.0,
                1.0,
                CurveKeyKind::Cubic {
                    left_tangent: 0.0,
                    right_tangent: 0.0,
                },
            ),
            CurveKey::new(
                2.0,
                0.0,
                CurveKeyKind::Cubic {
                    left_tangent: 0.0,
                    right_tangent: 0.0,
                },
            ),
        ]);
        assert_eq!(auto_slope(&hill.keys, 1), 0.0);
        assert_eq!(clamped_slope(&hill.keys, 1), 0.0);
        assert_eq!(auto_slope(&hill.keys, 0), 1.0);
        assert_eq!(infer_handle(&hill.keys, 1).mode, TangentMode::Auto);
        let auto_h = vec![CurveKeyHandles::new(TangentMode::Auto); 3];
        let at = value_at_authored(&hill, &auto_h, 0.5);
        assert!((at - 0.625).abs() < 1e-5, "{at}");

        let peak = curve_of(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 3.0, CurveKeyKind::Linear),
            CurveKey::new(2.0, 1.0, CurveKeyKind::Linear),
        ]);
        assert_eq!(auto_slope(&peak.keys, 1), 0.5);
        assert_eq!(clamped_slope(&peak.keys, 1), 0.0);
        assert_eq!(auto_slope(&peak.keys, 2), -2.0);
        let mut clamped_h = vec![CurveKeyHandles::new(TangentMode::AutoClamped); 3];
        let clamped_at = value_at_authored(&peak, &clamped_h, 1.5);
        assert!((clamped_at - 2.25).abs() < 1e-5, "{clamped_at}");
        clamped_h[1].mode = TangentMode::Auto;
        clamped_h[2].mode = TangentMode::Auto;
        let auto_at = value_at_authored(&peak, &clamped_h, 1.5);
        assert!((auto_at - 2.3125).abs() < 1e-5, "{auto_at}");
    }

    #[test]
    fn authored_sampling_matches_resolved_endpoints_and_repeated_segments() {
        use crate::curve::CurveExtrapolation;
        let mut curve = curve_of(vec![
            CurveKey::new(0.0, 1.0, CurveKeyKind::Linear),
            CurveKey::new(0.5, 3.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, -4.0, CurveKeyKind::Linear),
        ]);
        let handles = [
            CurveKeyHandles::new(TangentMode::Auto),
            CurveKeyHandles::new(TangentMode::AutoClamped),
            CurveKeyHandles::new(TangentMode::Auto),
        ];
        for mode in [
            CurveExtrapolation::Linear,
            CurveExtrapolation::LoopWithOffset,
            CurveExtrapolation::PingPong,
        ] {
            curve.pre = mode;
            curve.post = mode;
            let resolved = with_resolved_kinds(&curve, &handles);
            for t in [-0.25, 0.25, 0.5, 0.75, 1.25, 3.25] {
                assert_eq!(
                    value_at_authored(&curve, &handles, t).to_bits(),
                    resolved.value_at(t).to_bits()
                );
            }
        }
    }

    #[test]
    fn unweighted_handles_match_the_hermite_curve_bit_for_bit() {
        let curve = curve_of(vec![
            CurveKey::new(
                0.0,
                0.0,
                CurveKeyKind::Cubic {
                    left_tangent: 1.0,
                    right_tangent: 1.0,
                },
            ),
            CurveKey::new(
                1.0,
                1.0,
                CurveKeyKind::Cubic {
                    left_tangent: 0.0,
                    right_tangent: 0.0,
                },
            ),
            CurveKey::new(
                2.0,
                0.0,
                CurveKeyKind::Cubic {
                    left_tangent: -1.0,
                    right_tangent: -1.0,
                },
            ),
        ]);
        let inferred = infer_handles(&curve);
        assert!(inferred.iter().all(|h| h.mode != TangentMode::Free));
        for t in [0.0, 0.25, 0.5, 1.0, 1.5, 2.0] {
            assert_eq!(
                value_at_authored(&curve, &inferred, t).to_bits(),
                curve.value_at(t).to_bits()
            );
        }
        assert_eq!(bake_authored(&curve, &inferred, 30.0, 2.0), curve.bake(30.0, 2.0));
        assert!(value_at_authored(&curve, &[], 0.5).to_bits() == curve.value_at(0.5).to_bits());
    }

    #[test]
    fn weighted_bezier_hits_the_known_parameter_and_the_inverse() {
        let (x, y) = weighted_bezier_at_u((0.0, 0.0), (3.0, 0.0), 2.0, 2.0, (0.5, 0.5), 0.25);
        assert!((x - 0.890625).abs() < 1e-6, "{x}");
        assert!((y - 0.84375).abs() < 1e-6, "{y}");
        let (x_mid, y_mid) = weighted_bezier_at_u((0.0, 0.0), (3.0, 0.0), 2.0, 2.0, (0.5, 0.5), 0.5);
        assert!(
            (x_mid - 1.5).abs() < 1e-6 && y_mid.abs() < 1e-6,
            "{x_mid} {y_mid}"
        );

        let curve = curve_of(vec![
            CurveKey::new(
                0.0,
                0.0,
                CurveKeyKind::Cubic {
                    left_tangent: 2.0,
                    right_tangent: 2.0,
                },
            ),
            CurveKey::new(
                3.0,
                0.0,
                CurveKeyKind::Cubic {
                    left_tangent: 2.0,
                    right_tangent: 2.0,
                },
            ),
        ]);
        let weighted = vec![
            CurveKeyHandles {
                mode: TangentMode::Aligned,
                left_weight: 0.5,
                right_weight: 0.5,
            },
            CurveKeyHandles {
                mode: TangentMode::Aligned,
                left_weight: 0.5,
                right_weight: 0.5,
            },
        ];
        let y_at = value_at_authored(&curve, &weighted, 0.890625);
        assert!((y_at - 0.84375).abs() < 1e-4, "{y_at}");
        let mid = value_at_authored(&curve, &weighted, 1.5);
        assert!(mid.abs() < 1e-4, "{mid}");
        let baked = bake_authored(&curve, &weighted, 30.0, 3.0);
        let TrackCurve::Animated { times, values, .. } = &baked else {
            panic!("animated");
        };
        assert_eq!(times.len(), values.len());
        assert!(times.len() > 2);
    }

    #[test]
    fn euler_filter_removes_full_turns_and_keeps_a_half_turn() {
        let mut degrees = vec![0.0, 10.0, 350.0, 340.0];
        euler_filter_values(&mut degrees, 360.0);
        assert_eq!(degrees, vec![0.0, 10.0, -10.0, -20.0]);
        let mut flat = vec![0.0, 0.0, 360.0, 360.0];
        euler_filter_values(&mut flat, 360.0);
        assert_eq!(flat, vec![0.0, 0.0, 0.0, 0.0]);
        let mut half = vec![0.0, 180.0];
        euler_filter_values(&mut half, 360.0);
        assert_eq!(half, vec![0.0, 180.0]);
        let mut neg = vec![0.0, -180.0];
        euler_filter_values(&mut neg, 360.0);
        assert_eq!(neg, vec![0.0, 180.0]);

        let mut curve = curve_of(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 10.0, CurveKeyKind::Linear),
            CurveKey::new(2.0, 350.0, CurveKeyKind::Linear),
            CurveKey::new(3.0, 340.0, CurveKeyKind::Linear),
        ]);
        assert!(euler_filter_curve(&mut curve, 360.0));
        assert_eq!(
            curve.keys.iter().map(|k| k.value).collect::<Vec<_>>(),
            vec![0.0, 10.0, -10.0, -20.0]
        );
    }

    #[test]
    fn classification_matches_exact_slopes_and_weights_sanitize() {
        let keys = vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(
                1.0,
                1.0,
                CurveKeyKind::Cubic {
                    left_tangent: 0.25,
                    right_tangent: 0.25,
                },
            ),
            CurveKey::new(
                2.0,
                0.5,
                CurveKeyKind::Cubic {
                    left_tangent: 1.0,
                    right_tangent: -1.0,
                },
            ),
        ];
        // Middle slopes 0.25 equal the automatic slope (0.5 - 0) / (2 - 0). The key is an
        // extremum, so the clamped slope is 0, and a stored slope of 0.25 stays automatic.
        assert_eq!(infer_handle(&keys, 1).mode, TangentMode::Auto);
        let broken = infer_handle(&keys, 2);
        assert_eq!(broken.mode, TangentMode::Broken);
        let aligned = vec![CurveKey::new(
            0.0,
            0.0,
            CurveKeyKind::Cubic {
                left_tangent: 4.0,
                right_tangent: 4.0,
            },
        )];
        // One key: auto slope is 0 (span 0), stored 4 is aligned.
        assert_eq!(infer_handle(&aligned, 0).mode, TangentMode::Aligned);
        let nan_keys = vec![CurveKey::new(
            0.0,
            0.0,
            CurveKeyKind::Cubic {
                left_tangent: f32::NAN,
                right_tangent: f32::NAN,
            },
        )];
        assert_eq!(infer_handle(&nan_keys, 0).mode, TangentMode::Broken);
        assert_eq!(sanitize_weight(0.0), 0.0);
        assert_eq!(sanitize_weight(2.0), 1.0);
        assert_eq!(sanitize_weight(-0.2), 0.0);
        assert_eq!(sanitize_weight(f32::NAN), UNWEIGHTED_TANGENT_WEIGHT);
    }

    #[test]
    fn hold_outside_the_span_uses_the_boundary_value() {
        let curve = curve_of(vec![
            CurveKey::new(1.0, 2.0, CurveKeyKind::Linear),
            CurveKey::new(3.0, 4.0, CurveKeyKind::Linear),
        ]);
        let h = infer_handles(&curve);
        assert_eq!(value_at_authored(&curve, &h, -5.0), 2.0);
        let mut looping = curve.clone();
        looping.pre = CurveExtrapolation::Loop;
        looping.post = CurveExtrapolation::Loop;
        let h = infer_handles(&looping);
        assert!(value_at_authored(&looping, &h, 5.0).is_finite());
    }
}
