// SPDX-License-Identifier: MPL-2.0
//! Curve clean-up and retime operations shared by the curve editors (book
//! `agents/curve-cleanup.md`, ADR-13589).
//!
//! Every operation works on a span of keys (`first..=last`, indices into the sorted key list) of
//! one curve and is written once over the [`CurveKeys`] trait, which the animation clip curve
//! ([`Curve`]) and a sequence float or vec3 track ([`Channel`]) implement. The editors run an
//! operation on a copy of the curve and push the result as one undo entry, so a tool is always a
//! single undo step; the [`CleanupReport`] carries the key count before and after for the
//! editor's readout and the agent result.
//!
//! The tools:
//! - **Bake**: replaces the span with keys sampled at a fixed rate. Each baked key takes the
//!   curve's value and its slope (a central difference of the sampled curve), so the baked curve
//!   follows the original between samples. A key inside a held (step) segment stays held.
//! - **Reduce**: removes interior keys, left to right, while the curve stays within a tolerance of
//!   the original everywhere it is measured (16 samples per segment plus every original key).
//! - **Remove redundant**: Reduce with a tolerance near rounding error, so only keys that do not
//!   change the curve go.
//! - **Smooth**: replaces each interior value with a 1-2-1 weighted average of itself and its
//!   neighbors (the span's end keys stay).
//! - **Fix flips**: removes jumps of more than half a period between neighboring keys (an angle
//!   wrapping from 179° to -179°) by adding whole periods to the later keys of the span.
//!
//! [`retime`] maps the span's times (and optionally one component's values) linearly onto a new
//! box: the curve editor's retime box. Stored slopes scale with the box so the shape stretches
//! with it.

use regia_animation::curve::{Curve, CurveKey, CurveKeyKind};
use regia_animation::curve_tangents::{CurveKeyHandles, TangentMode, resolved_kind, value_at_authored};
use regia_framework::sequencer::edit::EditError;
use regia_framework::sequencer::{Channel, Ease, ScalarKey, Tangent, Vec3Key};

/// The most keys one bake may write (a long span at a high rate is refused instead of stalling
/// the editor).
pub const MAX_BAKED_KEYS: usize = 100_000;

/// Highest bake rate in keys per second.
pub const MAX_BAKE_RATE: f32 = 1000.0;

/// Samples per segment where a tool measures how far an edited curve is from the original.
const SAMPLES_PER_SEGMENT: usize = 16;

/// One clean-up tool and its parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CleanupTool {
    /// Resample the span at `rate` keys per second.
    Bake {
        /// Keys per second, in `(0, MAX_BAKE_RATE]`.
        rate: f32,
    },
    /// Remove keys while the curve stays within `tolerance` (value units) of the original.
    Reduce {
        /// Largest allowed change of the curve, in value units (`>= 0`).
        tolerance: f32,
    },
    /// One pass of 1-2-1 smoothing over the interior values.
    Smooth,
    /// Unwrap jumps larger than half of `period` (360 for degrees, τ for radians).
    FixFlips {
        /// The value period, `> 0`.
        period: f32,
    },
    /// Remove keys that do not change the curve.
    RemoveRedundant,
}

impl CleanupTool {
    /// The tool's agent name (`bake`, `reduce`, `smooth`, `fix_flips`, `remove_redundant`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Bake { .. } => "bake",
            Self::Reduce { .. } => "reduce",
            Self::Smooth => "smooth",
            Self::FixFlips { .. } => "fix_flips",
            Self::RemoveRedundant => "remove_redundant",
        }
    }

    /// The tool called `name` with its parameter (`rate`, `tolerance` or `period`; each has a
    /// default). `None` for an unknown name.
    #[must_use]
    pub fn from_name(
        name: &str,
        rate: Option<f32>,
        tolerance: Option<f32>,
        period: Option<f32>,
    ) -> Option<Self> {
        Some(match name {
            "bake" => Self::Bake {
                rate: rate.unwrap_or(DEFAULT_RATE),
            },
            "reduce" => Self::Reduce {
                tolerance: tolerance.unwrap_or(DEFAULT_TOLERANCE),
            },
            "smooth" => Self::Smooth,
            "fix_flips" => Self::FixFlips {
                period: period.unwrap_or(DEFAULT_PERIOD),
            },
            "remove_redundant" => Self::RemoveRedundant,
            _ => return None,
        })
    }

    /// Checks the tool's parameter.
    ///
    /// # Errors
    /// `curve_cleanup_bad_param` for a rate outside `(0, MAX_BAKE_RATE]`, a negative or
    /// non-finite tolerance, or a period that is not positive and finite.
    pub fn validate(&self) -> Result<(), EditError> {
        match *self {
            Self::Bake { rate } if !(rate > 0.0 && rate <= MAX_BAKE_RATE) => refuse(
                "curve_cleanup_bad_param",
                format!("bake rate {rate} is outside (0, {MAX_BAKE_RATE}] keys per second"),
            ),
            Self::Reduce { tolerance } if !(tolerance.is_finite() && tolerance >= 0.0) => refuse(
                "curve_cleanup_bad_param",
                format!("reduce tolerance {tolerance} must be a finite number >= 0"),
            ),
            Self::FixFlips { period } if !(period.is_finite() && period > 0.0) => refuse(
                "curve_cleanup_bad_param",
                format!("fix_flips period {period} must be a finite number > 0"),
            ),
            _ => Ok(()),
        }
    }
}

/// Default bake rate (keys per second).
pub const DEFAULT_RATE: f32 = 30.0;
/// Default reduce tolerance (value units).
pub const DEFAULT_TOLERANCE: f32 = 0.01;
/// Default flip period (degrees).
pub const DEFAULT_PERIOD: f32 = 360.0;

/// What one operation did: the curve's key count before and after, and the span's key indices
/// after the operation (the editor keeps them selected).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CleanupReport {
    /// Keys in the curve before.
    pub before: usize,
    /// Keys in the curve after.
    pub after: usize,
    /// Index of the span's first key after the operation.
    pub first: usize,
    /// Index of the span's last key after the operation.
    pub last: usize,
}

/// A retime: the keys `first..=last` move so their times run from `start` to `end`, and, with
/// `values`, component `component`'s values map from one range onto another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Retime {
    /// First key of the span.
    pub first: usize,
    /// Last key of the span (`== first` moves one key to `start`).
    pub last: usize,
    /// New time of the first key.
    pub start: f32,
    /// New time of the last key (`> start` unless the span is one key).
    pub end: f32,
    /// `([from_low, from_high], [to_low, to_high])`: values map linearly from the first range to
    /// the second. A zero-height source range only offsets.
    pub values: Option<([f32; 2], [f32; 2])>,
}

/// A curve the clean-up tools can edit: sorted keys with one or more value components that share
/// their times.
pub trait CurveKeys: Clone {
    /// Number of keys.
    fn len(&self) -> usize;
    /// Value components per key (1 for a float curve, 3 for a vec3 track).
    fn components(&self) -> usize;
    /// Time of key `i`.
    fn time(&self, i: usize) -> f32;
    /// Component `c` of key `i`.
    fn value(&self, i: usize, c: usize) -> f32;
    /// Sets component `c` of key `i`.
    fn set_value(&mut self, i: usize, c: usize, value: f32);
    /// Moves key `i` to time `t` (the caller keeps the order).
    fn set_time(&mut self, i: usize, t: f32);
    /// Multiplies the stored slopes of key `i` (both sides) by `factor[c]` per component. Slopes
    /// the curve computes from the neighbors stay computed.
    fn scale_slopes(&mut self, i: usize, factor: &[f32]);
    /// The curve's component `c` at time `t`, as it plays.
    fn sample(&self, t: f32, c: usize) -> f32;
    /// Removes key `i`.
    fn remove(&mut self, i: usize);
    /// Whether the segment starting at key `i` holds its value until the next key.
    fn holds(&self, i: usize) -> bool;
    /// Replaces keys `first..=last` with `baked` (at least two keys, the first at the old first
    /// key's time and the last at the old last key's time), keeping how the curve arrives at the
    /// first key and leaves the last.
    fn replace_span(&mut self, first: usize, last: usize, baked: &[BakedKey]);
}

/// One key a bake writes: its time, value and slope per component (up to three), and whether the
/// segment it starts holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BakedKey {
    /// Time in seconds.
    pub time: f32,
    /// Value per component.
    pub value: [f32; 3],
    /// Slope per component, in value units per second.
    pub slope: [f32; 3],
    /// The segment starting here holds (a step).
    pub hold: bool,
}

fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T, EditError> {
    Err(EditError {
        code,
        message: message.into(),
    })
}

/// The span `first..=last` of a curve with `len` keys, `None` meaning every key.
///
/// # Errors
/// `curve_cleanup_bad_span` when the curve has fewer than two keys or the span is out of range or
/// shorter than two keys.
pub fn span_of(len: usize, span: Option<(usize, usize)>) -> Result<(usize, usize), EditError> {
    if len < 2 {
        return refuse(
            "curve_cleanup_bad_span",
            format!("the curve has {len} key(s); a tool needs two"),
        );
    }
    let (first, last) = span.unwrap_or((0, len - 1));
    if first >= last || last >= len {
        return refuse(
            "curve_cleanup_bad_span",
            format!("span {first}..={last} is not two or more keys of the curve's {len}"),
        );
    }
    Ok((first, last))
}

/// Runs `tool` on keys `first..=last` (every key when `span` is `None`) of `keys` (component 0
/// for tools that edit one component's values).
///
/// # Errors
/// `curve_cleanup_bad_span`, `curve_cleanup_bad_param`, or `curve_cleanup_too_many_keys` when a
/// bake would write more than [`MAX_BAKED_KEYS`]. On an error `keys` is unchanged.
#[cfg(test)]
pub fn cleanup<K: CurveKeys>(
    keys: &mut K,
    tool: CleanupTool,
    span: Option<(usize, usize)>,
) -> Result<CleanupReport, EditError> {
    cleanup_component(keys, tool, span, 0)
}

/// Runs `tool` on keys `first..=last` (every key when `span` is `None`) of `keys`. Value-only
/// tools (`Smooth`, `FixFlips`) edit only `component`; tools that add or remove shared-time keys
/// (`Bake`, `Reduce`, `RemoveRedundant`) inspect every component.
///
/// # Errors
/// `curve_cleanup_bad_span`, `curve_cleanup_bad_param` (including a component out of range), or
/// `curve_cleanup_too_many_keys` when a bake would write more than [`MAX_BAKED_KEYS`]. On an
/// error `keys` is unchanged.
pub fn cleanup_component<K: CurveKeys>(
    keys: &mut K,
    tool: CleanupTool,
    span: Option<(usize, usize)>,
    component: usize,
) -> Result<CleanupReport, EditError> {
    tool.validate()?;
    let before = keys.len();
    let (first, last) = span_of(before, span)?;
    if component >= keys.components() {
        return refuse(
            "curve_cleanup_bad_param",
            format!(
                "component {component} is out of range for a {}-component curve",
                keys.components()
            ),
        );
    }
    let last = match tool {
        CleanupTool::Bake { rate } => bake(keys, first, last, rate)?,
        CleanupTool::Reduce { tolerance } => reduce(keys, first, last, tolerance),
        CleanupTool::RemoveRedundant => {
            let tolerance = redundant_tolerance(keys, first, last);
            reduce(keys, first, last, tolerance)
        }
        CleanupTool::Smooth => {
            smooth(keys, first, last, component);
            last
        }
        CleanupTool::FixFlips { period } => {
            fix_flips(keys, first, last, period, component);
            last
        }
    };
    Ok(CleanupReport {
        before,
        after: keys.len(),
        first,
        last,
    })
}

/// The tolerance below which a key changes nothing: rounding error of the span's value range.
fn redundant_tolerance<K: CurveKeys>(keys: &K, first: usize, last: usize) -> f32 {
    let mut range = 1.0_f32;
    for c in 0..keys.components() {
        let (lo, hi) = (first..=last).fold((f32::MAX, f32::MIN), |(lo, hi), i| {
            let v = keys.value(i, c);
            (lo.min(v), hi.max(v))
        });
        range = range.max(hi - lo);
    }
    range * 1e-5
}

/// Largest difference between `a` and `b` over every component, measured at `b`'s keys whose
/// times fall in `[t0, t1]` and [`SAMPLES_PER_SEGMENT`] points of each segment between them.
fn deviation<K: CurveKeys>(a: &K, b: &K, b_times: &[f32], t0: f32, t1: f32) -> f32 {
    let lo = b_times.partition_point(|&t| t < t0);
    let hi = b_times.partition_point(|&t| t <= t1);
    let mut times: Vec<f32> = Vec::with_capacity((hi - lo + 1) * SAMPLES_PER_SEGMENT + 2);
    times.push(t0);
    let mut prev = t0;
    for &t in b_times
        .get(lo..hi)
        .unwrap_or(&[])
        .iter()
        .chain(std::iter::once(&t1))
    {
        let span = t - prev;
        if span > 0.0 {
            for s in 1..=SAMPLES_PER_SEGMENT {
                times.push(prev + span * s as f32 / SAMPLES_PER_SEGMENT as f32);
            }
            prev = t;
        }
    }
    let mut worst = 0.0_f32;
    for t in times {
        for c in 0..a.components() {
            let d = (a.sample(t, c) - b.sample(t, c)).abs();
            if d.is_nan() {
                return f32::INFINITY;
            }
            worst = worst.max(d);
        }
    }
    worst
}

/// Greedy key reduction; returns the span's new last index.
fn reduce<K: CurveKeys>(keys: &mut K, first: usize, mut last: usize, tolerance: f32) -> usize {
    let original = keys.clone();
    let times: Vec<f32> = (0..original.len()).map(|i| original.time(i)).collect();
    let mut i = first + 1;
    while i < last {
        let mut trial = keys.clone();
        trial.remove(i);
        // Removing key `i` changes the segments touching it and, where neighbors compute their
        // slopes from their neighbors, the segment on either side of those.
        let t0 = keys.time(i.saturating_sub(2));
        let t1 = keys.time((i + 2).min(keys.len() - 1));
        if deviation(&trial, &original, &times, t0, t1) <= tolerance {
            *keys = trial;
            last -= 1;
        } else {
            i += 1;
        }
    }
    last
}

/// One pass of 1-2-1 smoothing over the span's interior values of `component`.
fn smooth<K: CurveKeys>(keys: &mut K, first: usize, last: usize, component: usize) {
    let original = keys.clone();
    for i in first + 1..last {
        let v = 0.25 * original.value(i - 1, component)
            + 0.5 * original.value(i, component)
            + 0.25 * original.value(i + 1, component);
        keys.set_value(i, component, v);
    }
}

/// Unwraps jumps of more than half a period between neighboring keys of the span for `component`.
fn fix_flips<K: CurveKeys>(keys: &mut K, first: usize, last: usize, period: f32, component: usize) {
    let mut offset = 0.0_f32;
    let mut prev = keys.value(first, component);
    for i in first + 1..=last {
        let raw = keys.value(i, component);
        let jump = raw - prev;
        prev = raw;
        offset -= (jump / period).round() * period;
        if offset != 0.0 {
            keys.set_value(i, component, raw + offset);
        }
    }
}

/// Resamples the span at `rate`; returns the span's new last index.
fn bake<K: CurveKeys>(keys: &mut K, first: usize, last: usize, rate: f32) -> Result<usize, EditError> {
    let (t0, t1) = (keys.time(first), keys.time(last));
    let duration = t1 - t0;
    let steps = (f64::from(duration) * f64::from(rate)).floor();
    if !steps.is_finite() || steps + 2.0 > MAX_BAKED_KEYS as f64 {
        return refuse(
            "curve_cleanup_too_many_keys",
            format!("baking {duration} s at {rate} keys/s would write more than {MAX_BAKED_KEYS} keys"),
        );
    }
    let step = 1.0 / rate;
    let mut times: Vec<f32> = (0..=steps as usize).map(|k| t0 + k as f32 * step).collect();
    // The span's last key is always baked; a grid sample closer than a tenth of a step to it
    // would make a near-duplicate key, while keeping at least the start sample.
    while times.len() > 1 && times.last().is_some_and(|&t| t > t1 - step * 0.1) {
        times.pop();
    }
    times.push(t1);
    let original = keys.clone();
    let key_times: Vec<f32> = (0..original.len()).map(|i| original.time(i)).collect();
    let h = (step * 0.05).min(duration * 0.25);
    let n = times.len();
    let baked: Vec<BakedKey> = times
        .iter()
        .enumerate()
        .map(|(k, &t)| {
            let mut value = [0.0; 3];
            let mut slope = [0.0; 3];
            let comps = original.components().min(3);
            for (c, (v, s)) in value.iter_mut().zip(slope.iter_mut()).enumerate().take(comps) {
                let v0 = original.sample(t, c);
                *v = v0;
                if h > 0.0 {
                    // Second-order one-sided differences at the span's ends keep the slope inside
                    // the span without first-order bias on curved segments.
                    if k == 0 && t + 2.0 * h <= t1 {
                        let v1 = original.sample(t + h, c);
                        let v2 = original.sample(t + 2.0 * h, c);
                        *s = (-3.0 * v0 + 4.0 * v1 - v2) / (2.0 * h);
                    } else if k + 1 == n && t - 2.0 * h >= t0 {
                        let v1 = original.sample(t - h, c);
                        let v2 = original.sample(t - 2.0 * h, c);
                        *s = (3.0 * v0 - 4.0 * v1 + v2) / (2.0 * h);
                    } else {
                        let a = (t - h).max(t0);
                        let b = (t + h).min(t1);
                        if b > a {
                            *s = (original.sample(b, c) - original.sample(a, c)) / (b - a);
                        }
                    }
                }
            }
            // The original segment `t` falls in (the one the key at or before `t` starts).
            let segment = key_times.partition_point(|&kt| kt <= t).saturating_sub(1);
            BakedKey {
                time: t,
                value,
                slope,
                hold: original.holds(segment),
            }
        })
        .collect();
    keys.replace_span(first, last, &baked);
    Ok(first + baked.len() - 1)
}

/// A clean-up tool or a retime, as one edit of a curve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CleanupOp {
    /// A clean-up tool on a key range (every key when `None`).
    Tool {
        tool: CleanupTool,
        span: Option<(usize, usize)>,
    },
    /// The retime box.
    Retime(Retime),
}

impl CleanupOp {
    /// Runs the edit on `keys`; value-only tools (`Smooth`, `FixFlips`) and `Retime` value mapping
    /// edit component `component`.
    pub(crate) fn run<K: CurveKeys>(
        &self,
        keys: &mut K,
        component: usize,
    ) -> Result<CleanupReport, EditError> {
        match self {
            Self::Tool { tool, span } => cleanup_component(keys, *tool, *span, component),
            Self::Retime(r) => retime(keys, r, component),
        }
    }

    /// The Clip panel and the agent edit the same keys and handles as one undo step.
    pub(crate) fn run_authored(
        &self,
        curve: &mut Curve,
        handles: &mut Vec<CurveKeyHandles>,
    ) -> Result<CleanupReport, EditError> {
        if handles.is_empty() || handles.len() != curve.keys.len() {
            let result = self.run(curve, 0)?;
            // A stale list must not become valid if a later edit happens to match its length.
            handles.clear();
            return Ok(result);
        }
        let mut keys = ClipKeys {
            curve: std::mem::take(curve),
            handles: std::mem::take(handles),
        };
        let result = self.run(&mut keys, 0);
        *curve = keys.curve;
        *handles = keys.handles;
        result
    }

    /// The agent name of the edit (a tool name, or `retime`).
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Tool { tool, .. } => tool.name(),
            Self::Retime(_) => "retime",
        }
    }
}

/// Applies `retime` to `keys`, mapping values of component `component` when it has a value
/// range.
///
/// # Errors
/// `curve_cleanup_bad_span` for a span out of range; `curve_cleanup_overlap` when the new times
/// would reach a neighboring key outside the span or run backwards; `curve_cleanup_bad_param` for
/// a non-finite number or a component out of range. On an error `keys` is unchanged.
pub fn retime<K: CurveKeys>(
    keys: &mut K,
    retime: &Retime,
    component: usize,
) -> Result<CleanupReport, EditError> {
    let len = keys.len();
    let Retime {
        first,
        last,
        start,
        end,
        values,
    } = *retime;
    if first > last || last >= len {
        return refuse(
            "curve_cleanup_bad_span",
            format!("span {first}..={last} is not inside the curve's {len} keys"),
        );
    }
    let finite_values = values.is_none_or(|(a, b)| a.iter().chain(b.iter()).all(|v| v.is_finite()));
    if !start.is_finite() || !end.is_finite() || !finite_values || component >= keys.components() {
        return refuse(
            "curve_cleanup_bad_param",
            "retime needs finite start, end and values and a component of the curve",
        );
    }
    let (t0, t1) = (keys.time(first), keys.time(last));
    let end = if first == last { start } else { end };
    if first < last && end <= start {
        return refuse(
            "curve_cleanup_overlap",
            format!("retime end {end} must be after start {start}"),
        );
    }
    if (first > 0 && start <= keys.time(first - 1)) || (last + 1 < len && end >= keys.time(last + 1)) {
        return refuse(
            "curve_cleanup_overlap",
            format!("retimed keys {start}..{end} would reach a key outside the span"),
        );
    }
    let time_scale = if t1 > t0 { (end - start) / (t1 - t0) } else { 1.0 };
    let (value_scale, map_value) = match values {
        Some(([a, b], [c, d])) => {
            let scale = if b != a { (d - c) / (b - a) } else { 1.0 };
            (scale, Some((a, c, scale)))
        }
        None => (1.0, None),
    };
    let mut factor = vec![1.0 / time_scale; keys.components()];
    if let Some(f) = factor.get_mut(component) {
        *f *= value_scale;
    }
    for i in first..=last {
        let t = keys.time(i);
        keys.set_time(i, start + (t - t0) * time_scale);
        if let Some((from, to, scale)) = map_value {
            let v = keys.value(i, component);
            keys.set_value(i, component, to + (v - from) * scale);
        }
        keys.scale_slopes(i, &factor);
    }
    Ok(CleanupReport {
        before: len,
        after: len,
        first,
        last,
    })
}

// ---- adapters -------------------------------------------------------------------------------

impl CurveKeys for Curve {
    fn len(&self) -> usize {
        self.keys.len()
    }

    fn components(&self) -> usize {
        1
    }

    fn time(&self, i: usize) -> f32 {
        self.keys.get(i).map_or(0.0, |k| k.location)
    }

    fn value(&self, i: usize, _c: usize) -> f32 {
        self.keys.get(i).map_or(0.0, |k| k.value)
    }

    fn set_value(&mut self, i: usize, _c: usize, value: f32) {
        if let Some(k) = self.keys.get_mut(i) {
            k.value = value;
        }
    }

    fn set_time(&mut self, i: usize, t: f32) {
        if let Some(k) = self.keys.get_mut(i) {
            k.location = t;
        }
    }

    fn scale_slopes(&mut self, i: usize, factor: &[f32]) {
        let f = factor.first().copied().unwrap_or(1.0);
        if let Some(CurveKey {
            kind:
                CurveKeyKind::Cubic {
                    left_tangent,
                    right_tangent,
                },
            ..
        }) = self.keys.get_mut(i)
        {
            *left_tangent *= f;
            *right_tangent *= f;
        }
    }

    fn sample(&self, t: f32, _c: usize) -> f32 {
        self.value_at(t)
    }

    fn remove(&mut self, i: usize) {
        self.remove_key(i);
    }

    fn holds(&self, i: usize) -> bool {
        self.keys.get(i).is_some_and(|k| k.kind == CurveKeyKind::Constant)
    }

    fn replace_span(&mut self, first: usize, last: usize, baked: &[BakedKey]) {
        let (Some(old_first), Some(old_last)) = (self.keys.get(first).copied(), self.keys.get(last).copied())
        else {
            return;
        };
        let n = baked.len();
        let is_final = last + 1 == self.keys.len();
        let new: Vec<CurveKey> = baked
            .iter()
            .enumerate()
            .map(|(k, b)| {
                let slope = b.slope[0];
                let kind = if k + 1 == n {
                    // The last key keeps how the curve leaves it; a cubic key also takes the
                    // baked arriving slope.
                    match old_last.kind {
                        CurveKeyKind::Cubic { right_tangent, .. } => CurveKeyKind::Cubic {
                            left_tangent: slope,
                            right_tangent,
                        },
                        _ if is_final => CurveKeyKind::Cubic {
                            left_tangent: slope,
                            right_tangent: slope,
                        },
                        other => other,
                    }
                } else if b.hold {
                    CurveKeyKind::Constant
                } else if k == 0 {
                    // The first key keeps how the curve arrives at it: its own arriving slope
                    // when cubic, otherwise the zero slope a cubic segment arrives with.
                    let left_tangent = match old_first.kind {
                        CurveKeyKind::Cubic { left_tangent, .. } => left_tangent,
                        _ => 0.0,
                    };
                    CurveKeyKind::Cubic {
                        left_tangent,
                        right_tangent: slope,
                    }
                } else {
                    CurveKeyKind::Cubic {
                        left_tangent: slope,
                        right_tangent: slope,
                    }
                };
                CurveKey::new(b.time, b.value[0], kind)
            })
            .collect();
        self.keys.splice(first..=last, new);
    }
}

/// The curve and its one-to-one handle list must stay together in reduction trial copies.
#[derive(Clone)]
struct ClipKeys {
    curve: Curve,
    handles: Vec<CurveKeyHandles>,
}

impl CurveKeys for ClipKeys {
    fn len(&self) -> usize {
        self.curve.keys.len()
    }

    fn components(&self) -> usize {
        1
    }

    fn time(&self, i: usize) -> f32 {
        self.curve.time(i)
    }

    fn value(&self, i: usize, c: usize) -> f32 {
        self.curve.value(i, c)
    }

    fn set_value(&mut self, i: usize, c: usize, value: f32) {
        self.curve.set_value(i, c, value);
    }

    fn set_time(&mut self, i: usize, t: f32) {
        self.curve.set_time(i, t);
    }

    fn scale_slopes(&mut self, i: usize, factor: &[f32]) {
        self.curve.scale_slopes(i, factor);
    }

    fn sample(&self, t: f32, _c: usize) -> f32 {
        value_at_authored(&self.curve, &self.handles, t)
    }

    fn remove(&mut self, i: usize) {
        if self.curve.remove_key(i).is_some() {
            self.handles.remove(i);
        }
    }

    fn holds(&self, i: usize) -> bool {
        self.handles
            .get(i)
            .is_some_and(|h| h.mode == TangentMode::Constant)
    }

    fn replace_span(&mut self, first: usize, last: usize, baked: &[BakedKey]) {
        let left = self.handles[first].left_weight;
        let right = self.handles[last].right_weight;
        // Resolve both boundary slopes before changing their neighbors. Slopes on baked
        // keys are explicit, even if one happens to match an automatic slope.
        for i in [first, last] {
            self.curve.keys[i].kind = resolved_kind(&self.curve.keys, &self.handles, i);
        }
        self.curve.replace_span(first, last, baked);
        let end = first + baked.len();
        let replacement = self.curve.keys[first..end].iter().map(|key| {
            CurveKeyHandles::new(match key.kind {
                CurveKeyKind::Linear => TangentMode::Linear,
                CurveKeyKind::Constant => TangentMode::Constant,
                CurveKeyKind::Cubic {
                    left_tangent,
                    right_tangent,
                } if left_tangent == right_tangent => TangentMode::Aligned,
                CurveKeyKind::Cubic { .. } => TangentMode::Broken,
            })
        });
        self.handles.splice(first..=last, replacement);
        self.handles[first].left_weight = left;
        self.handles[end - 1].right_weight = right;
    }
}

/// Float and vec3 tracks; other channel kinds have no keys a curve editor shows (length 0).
impl CurveKeys for Channel {
    fn len(&self) -> usize {
        match self {
            Channel::Float(keys) => keys.len(),
            Channel::Vec3(keys) => keys.len(),
            _ => 0,
        }
    }

    fn components(&self) -> usize {
        match self {
            Channel::Vec3(_) => 3,
            _ => 1,
        }
    }

    fn time(&self, i: usize) -> f32 {
        match self {
            Channel::Float(keys) => keys.get(i).map_or(0.0, |k| k.time),
            Channel::Vec3(keys) => keys.get(i).map_or(0.0, |k| k.time),
            _ => 0.0,
        }
    }

    fn value(&self, i: usize, c: usize) -> f32 {
        match self {
            Channel::Float(keys) => keys.get(i).map_or(0.0, |k| k.value),
            Channel::Vec3(keys) => keys.get(i).and_then(|k| k.value.get(c).copied()).unwrap_or(0.0),
            _ => 0.0,
        }
    }

    fn set_value(&mut self, i: usize, c: usize, value: f32) {
        match self {
            Channel::Float(keys) => {
                if let Some(k) = keys.get_mut(i) {
                    k.value = value;
                }
            }
            Channel::Vec3(keys) => {
                if let Some(v) = keys.get_mut(i).and_then(|k| k.value.get_mut(c)) {
                    *v = value;
                }
            }
            _ => {}
        }
    }

    fn set_time(&mut self, i: usize, t: f32) {
        match self {
            Channel::Float(keys) => {
                if let Some(k) = keys.get_mut(i) {
                    k.time = t;
                }
            }
            Channel::Vec3(keys) => {
                if let Some(k) = keys.get_mut(i) {
                    k.time = t;
                }
            }
            _ => {}
        }
    }

    fn scale_slopes(&mut self, i: usize, factor: &[f32]) {
        let f = |c: usize| factor.get(c).copied().unwrap_or(1.0);
        match self {
            Channel::Float(keys) => {
                if let Some(k) = keys.get_mut(i) {
                    k.tangent = match k.tangent {
                        Tangent::Aligned(s) => Tangent::Aligned(s * f(0)),
                        Tangent::Broken(a, b) => Tangent::Broken(a * f(0), b * f(0)),
                        other => other,
                    };
                }
            }
            Channel::Vec3(keys) => {
                if let Some(k) = keys.get_mut(i) {
                    let scale = |s: [f32; 3]| [s[0] * f(0), s[1] * f(1), s[2] * f(2)];
                    k.tangent = match k.tangent {
                        Tangent::Aligned(s) => Tangent::Aligned(scale(s)),
                        Tangent::Broken(a, b) => Tangent::Broken(scale(a), scale(b)),
                        other => other,
                    };
                }
            }
            _ => {}
        }
    }

    fn sample(&self, t: f32, c: usize) -> f32 {
        self.sample_component(t, c).unwrap_or(0.0)
    }

    fn remove(&mut self, i: usize) {
        match self {
            Channel::Float(keys) if i < keys.len() => {
                keys.remove(i);
            }
            Channel::Vec3(keys) if i < keys.len() => {
                keys.remove(i);
            }
            _ => {}
        }
    }

    fn holds(&self, i: usize) -> bool {
        match self {
            Channel::Float(keys) => keys.get(i).is_some_and(|k| k.ease == Ease::Step),
            Channel::Vec3(keys) => keys.get(i).is_some_and(|k| k.ease == Ease::Step),
            _ => false,
        }
    }

    fn replace_span(&mut self, first: usize, last: usize, baked: &[BakedKey]) {
        let n = baked.len();
        if n < 2 || last >= self.len() || first >= last {
            return;
        }
        // The span's ends keep the slopes the curve arrives and leaves with, resolved now so a
        // computed (auto or linear) tangent does not change when its neighbors are replaced.
        let comps = self.components();
        let mut arrive = [0.0_f32; 3];
        let mut leave = [0.0_f32; 3];
        for (c, (a, l)) in arrive.iter_mut().zip(leave.iter_mut()).enumerate().take(comps) {
            *a = self.tangent_slopes(first, c).map_or(0.0, |s| s.0);
            *l = self.tangent_slopes(last, c).map_or(0.0, |s| s.1);
        }
        let ease_of = |k: usize, b: &BakedKey, last_ease: Ease| {
            if k + 1 == n {
                last_ease
            } else if b.hold {
                Ease::Step
            } else {
                Ease::Bezier
            }
        };
        let sides = |k: usize, b: &BakedKey| -> ([f32; 3], [f32; 3]) {
            let incoming = if k == 0 { arrive } else { b.slope };
            let outgoing = if k + 1 == n { leave } else { b.slope };
            (incoming, outgoing)
        };
        match self {
            Channel::Float(keys) => {
                let Some(last_key) = keys.get(last) else {
                    return;
                };
                let last_ease = last_key.ease;
                let new: Vec<_> = baked
                    .iter()
                    .enumerate()
                    .map(|(k, b)| {
                        let (i, o) = sides(k, b);
                        let mut key = ScalarKey::new(b.time, b.value[0], ease_of(k, b, last_ease));
                        key.tangent = if i[0] == o[0] {
                            Tangent::Aligned(i[0])
                        } else {
                            Tangent::Broken(i[0], o[0])
                        };
                        key
                    })
                    .collect();
                keys.splice(first..=last, new);
            }
            Channel::Vec3(keys) => {
                let Some(last_key) = keys.get(last) else {
                    return;
                };
                let last_ease = last_key.ease;
                let new: Vec<_> = baked
                    .iter()
                    .enumerate()
                    .map(|(k, b)| {
                        let (i, o) = sides(k, b);
                        let mut key = Vec3Key::new(b.time, b.value, ease_of(k, b, last_ease));
                        key.tangent = if i == o {
                            Tangent::Aligned(i)
                        } else {
                            Tangent::Broken(i, o)
                        };
                        key
                    })
                    .collect();
                keys.splice(first..=last, new);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear(points: &[(f32, f32)]) -> Curve {
        Curve::from(
            points
                .iter()
                .map(|&(t, v)| CurveKey::new(t, v, CurveKeyKind::Linear))
                .collect::<Vec<_>>(),
        )
    }

    fn max_gap(a: &impl CurveKeys, b: &impl CurveKeys, t0: f32, t1: f32) -> f32 {
        (0..=400)
            .map(|s| {
                let t = t0 + (t1 - t0) * s as f32 / 400.0;
                (0..a.components())
                    .map(|c| (a.sample(t, c) - b.sample(t, c)).abs())
                    .fold(0.0, f32::max)
            })
            .fold(0.0, f32::max)
    }

    /// A sine sampled densely as linear keys.
    fn sine(keys: usize) -> Curve {
        let pts: Vec<(f32, f32)> = (0..keys)
            .map(|i| {
                let t = i as f32 / (keys - 1) as f32;
                (t, (t * std::f32::consts::TAU).sin())
            })
            .collect();
        linear(&pts)
    }

    #[test]
    fn curve_cleanup_remove_redundant_drops_only_keys_on_the_line() {
        // Keys 1 and 2 lie on the straight line from key 0 to key 3; key 4 is a corner.
        let mut c = linear(&[(0.0, 0.0), (1.0, 1.0), (2.0, 2.0), (3.0, 3.0), (4.0, 0.0)]);
        let before = c.clone();
        let report = cleanup(&mut c, CleanupTool::RemoveRedundant, None).expect("the edit applies");
        assert_eq!((report.before, report.after), (5, 3));
        assert_eq!(report.last, 2);
        assert!(max_gap(&c, &before, 0.0, 4.0) < 1e-5);
    }

    #[test]
    fn curve_cleanup_reduce_stays_within_tolerance() {
        let mut c = sine(201);
        let before = c.clone();
        let report =
            cleanup(&mut c, CleanupTool::Reduce { tolerance: 0.01 }, None).expect("the edit applies");
        assert_eq!(report.before, 201);
        assert!(report.after < 60, "reduce kept {} of 201 keys", report.after);
        assert!(max_gap(&c, &before, 0.0, 1.0) <= 0.01 + 1e-5);
        // A zero tolerance on a curved line removes nothing.
        let mut d = sine(21);
        let r = cleanup(&mut d, CleanupTool::Reduce { tolerance: 0.0 }, None).expect("the edit applies");
        assert_eq!(r.after, 21);
    }

    #[test]
    fn curve_cleanup_bake_resamples_at_the_rate_and_follows_the_curve() {
        let mut c = Curve::from(vec![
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
                2.0,
                CurveKeyKind::Cubic {
                    left_tangent: 0.0,
                    right_tangent: 0.0,
                },
            ),
        ]);
        let before = c.clone();
        let report = cleanup(&mut c, CleanupTool::Bake { rate: 10.0 }, None).expect("the edit applies");
        assert_eq!((report.before, report.after), (2, 11));
        assert!((c.keys[5].location - 0.5).abs() < 1e-6);
        assert!(
            max_gap(&c, &before, 0.0, 1.0) < 2e-3,
            "{}",
            max_gap(&c, &before, 0.0, 1.0)
        );
        // Bake then reduce comes back to few keys.
        let r = cleanup(&mut c, CleanupTool::Reduce { tolerance: 0.01 }, None).expect("the edit applies");
        assert!(r.after <= 4, "{}", r.after);
    }

    #[test]
    fn curve_cleanup_bake_keeps_steps_and_the_keys_outside_the_span() {
        let mut c = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 1.0, CurveKeyKind::Constant),
            CurveKey::new(2.0, 5.0, CurveKeyKind::Linear),
            CurveKey::new(3.0, 0.0, CurveKeyKind::Linear),
        ]);
        let report =
            cleanup(&mut c, CleanupTool::Bake { rate: 4.0 }, Some((1, 2))).expect("the edit applies");
        assert_eq!(report.after, 4 - 2 + 5);
        assert_eq!(report.last, 5);
        assert_eq!(c.keys[0], CurveKey::new(0.0, 0.0, CurveKeyKind::Linear));
        assert_eq!(c.keys[6], CurveKey::new(3.0, 0.0, CurveKeyKind::Linear));
        // The held segment stays held at 1 until its last baked key.
        assert!(
            c.keys[1..5]
                .iter()
                .all(|k| k.value == 1.0 && k.kind == CurveKeyKind::Constant)
        );
        assert_eq!(c.keys[5].value, 5.0);
    }

    #[test]
    fn curve_cleanup_bake_refuses_a_runaway_rate() {
        let mut c = linear(&[(0.0, 0.0), (1000.0, 1.0)]);
        let e = cleanup(&mut c, CleanupTool::Bake { rate: 1000.0 }, None).expect_err("the edit is refused");
        assert_eq!(e.code, "curve_cleanup_too_many_keys");
        assert_eq!(c.keys.len(), 2);
        let e = cleanup(&mut c, CleanupTool::Bake { rate: 0.0 }, None).expect_err("the edit is refused");
        assert_eq!(e.code, "curve_cleanup_bad_param");
    }

    #[test]
    fn curve_cleanup_smooth_averages_interior_values() {
        let mut c = linear(&[(0.0, 0.0), (1.0, 4.0), (2.0, 0.0), (3.0, 4.0), (4.0, 0.0)]);
        let report = cleanup(&mut c, CleanupTool::Smooth, None).expect("the edit applies");
        assert_eq!((report.before, report.after), (5, 5));
        let values: Vec<f32> = c.keys.iter().map(|k| k.value).collect();
        assert_eq!(values, vec![0.0, 2.0, 2.0, 2.0, 0.0]);
    }

    #[test]
    fn curve_cleanup_fix_flips_unwraps_angles() {
        let mut c = linear(&[
            (0.0, 170.0),
            (1.0, 178.0),
            (2.0, -176.0),
            (3.0, -170.0),
            (4.0, 175.0),
        ]);
        cleanup(&mut c, CleanupTool::FixFlips { period: 360.0 }, None).expect("the edit applies");
        let values: Vec<f32> = c.keys.iter().map(|k| k.value).collect();
        assert_eq!(values, vec![170.0, 178.0, 184.0, 190.0, 175.0]);
    }

    #[test]
    fn curve_cleanup_refuses_a_bad_span() {
        let mut c = linear(&[(0.0, 0.0), (1.0, 1.0)]);
        for span in [(1, 1), (0, 2), (1, 0)] {
            let e = cleanup(&mut c, CleanupTool::Smooth, Some(span)).expect_err("the edit is refused");
            assert_eq!(e.code, "curve_cleanup_bad_span", "{span:?}");
        }
        let mut one = linear(&[(0.0, 0.0)]);
        assert_eq!(
            cleanup(&mut one, CleanupTool::Smooth, None)
                .expect_err("the edit is refused")
                .code,
            "curve_cleanup_bad_span"
        );
    }

    #[test]
    fn curve_cleanup_channel_tools_keep_vec3_components_together() {
        let keys: Vec<Vec3Key> = (0..=20)
            .map(|i| {
                let t = i as f32 * 0.1;
                Vec3Key::new(t, [t, 2.0 * t, 5.0], Ease::Linear)
            })
            .collect();
        let mut ch = Channel::Vec3(keys);
        let before = ch.clone();
        let report = cleanup(&mut ch, CleanupTool::RemoveRedundant, None).expect("the edit applies");
        assert_eq!((report.before, report.after), (21, 2));
        assert!(max_gap(&ch, &before, 0.0, 2.0) < 1e-4);
        let report = cleanup(&mut ch, CleanupTool::Bake { rate: 5.0 }, None).expect("the edit applies");
        assert_eq!(report.after, 11);
        assert!(
            max_gap(&ch, &before, 0.0, 2.0) < 1e-3,
            "{}",
            max_gap(&ch, &before, 0.0, 2.0)
        );
    }

    #[test]
    fn curve_cleanup_channel_bake_keeps_the_span_edges() {
        let mut ch = Channel::Float(vec![
            ScalarKey::new(0.0, 0.0, Ease::Smooth),
            ScalarKey::new(1.0, 1.0, Ease::Smooth),
            ScalarKey::new(2.0, 0.0, Ease::Bezier),
            ScalarKey::new(3.0, 1.0, Ease::Linear),
        ]);
        let before = ch.clone();
        cleanup(&mut ch, CleanupTool::Bake { rate: 20.0 }, Some((0, 2))).expect("the edit applies");
        assert_eq!(ch.len(), 20 * 2 + 1 + 1);
        assert!(
            max_gap(&ch, &before, 0.0, 3.0) < 5e-3,
            "{}",
            max_gap(&ch, &before, 0.0, 3.0)
        );
    }

    #[test]
    fn curve_cleanup_retime_maps_times_values_and_slopes() {
        let mut c = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(
                1.0,
                1.0,
                CurveKeyKind::Cubic {
                    left_tangent: 1.0,
                    right_tangent: 1.0,
                },
            ),
            CurveKey::new(2.0, 3.0, CurveKeyKind::Linear),
            CurveKey::new(5.0, 0.0, CurveKeyKind::Linear),
        ]);
        let r = Retime {
            first: 1,
            last: 2,
            start: 1.5,
            end: 3.5,
            values: Some(([1.0, 3.0], [1.0, 5.0])),
        };
        retime(&mut c, &r, 0).expect("the edit applies");
        assert_eq!((c.keys[1].location, c.keys[1].value), (1.5, 1.0));
        assert_eq!((c.keys[2].location, c.keys[2].value), (3.5, 5.0));
        // Twice the time and twice the value: the slope is unchanged.
        assert_eq!(
            c.keys[1].kind,
            CurveKeyKind::Cubic {
                left_tangent: 1.0,
                right_tangent: 1.0,
            }
        );
        // Reaching a neighbor is refused and changes nothing.
        let snapshot = c.clone();
        let over = Retime {
            first: 1,
            last: 2,
            start: 0.0,
            end: 2.0,
            values: None,
        };
        assert_eq!(
            retime(&mut c, &over, 0).expect_err("the edit is refused").code,
            "curve_cleanup_overlap"
        );
        assert_eq!(c, snapshot);
        let backwards = Retime {
            first: 1,
            last: 2,
            start: 3.0,
            end: 2.0,
            values: None,
        };
        assert_eq!(
            retime(&mut c, &backwards, 0)
                .expect_err("the edit is refused")
                .code,
            "curve_cleanup_overlap"
        );
    }

    #[test]
    fn curve_cleanup_retime_scales_channel_slopes_per_component() {
        let mut k = Vec3Key::new(1.0, [1.0, 1.0, 1.0], Ease::Bezier);
        k.tangent = Tangent::Aligned([2.0, 2.0, 2.0]);
        let mut ch = Channel::Vec3(vec![
            Vec3Key::new(0.0, [0.0; 3], Ease::Bezier),
            k,
            Vec3Key::new(2.0, [0.0; 3], Ease::Bezier),
        ]);
        let r = Retime {
            first: 1,
            last: 1,
            start: 1.25,
            end: 0.0,
            values: Some(([0.0, 1.0], [0.0, 3.0])),
        };
        retime(&mut ch, &r, 1).expect("the edit applies");
        let Channel::Vec3(keys) = &ch else { unreachable!() };
        assert_eq!(keys[1].time, 1.25);
        assert_eq!(keys[1].value, [1.0, 3.0, 1.0]);
        assert_eq!(keys[1].tangent, Tangent::Aligned([2.0, 6.0, 2.0]));
    }

    #[test]
    fn curve_cleanup_smooth_and_fix_flips_honor_vec3_component() {
        let mut ch = Channel::Vec3(vec![
            Vec3Key::new(0.0, [0.0, 0.0, 0.0], Ease::Linear),
            Vec3Key::new(1.0, [10.0, 4.0, 20.0], Ease::Linear),
            Vec3Key::new(2.0, [0.0, 0.0, 0.0], Ease::Linear),
            Vec3Key::new(3.0, [10.0, 4.0, 20.0], Ease::Linear),
            Vec3Key::new(4.0, [0.0, 0.0, 0.0], Ease::Linear),
        ]);
        CleanupOp::Tool {
            tool: CleanupTool::Smooth,
            span: None,
        }
        .run(&mut ch, 1)
        .expect("smooth y");
        let Channel::Vec3(keys) = &ch else { unreachable!() };
        let comp = |c: usize| keys.iter().map(|k| k.value[c]).collect::<Vec<_>>();
        assert_eq!(comp(1), vec![0.0, 2.0, 2.0, 2.0, 0.0], "y smoothed");
        assert_eq!(comp(0), vec![0.0, 10.0, 0.0, 10.0, 0.0], "x untouched");
        assert_eq!(comp(2), vec![0.0, 20.0, 0.0, 20.0, 0.0], "z untouched");

        let mut angles = Channel::Vec3(vec![
            Vec3Key::new(0.0, [170.0, 170.0, 170.0], Ease::Linear),
            Vec3Key::new(1.0, [178.0, 178.0, 178.0], Ease::Linear),
            Vec3Key::new(2.0, [-176.0, -176.0, -176.0], Ease::Linear),
            Vec3Key::new(3.0, [-170.0, -170.0, -170.0], Ease::Linear),
        ]);
        CleanupOp::Tool {
            tool: CleanupTool::FixFlips { period: 360.0 },
            span: None,
        }
        .run(&mut angles, 1)
        .expect("fix_flips y");
        let Channel::Vec3(keys) = &angles else {
            unreachable!()
        };
        let comp = |c: usize| keys.iter().map(|k| k.value[c]).collect::<Vec<_>>();
        assert_eq!(comp(1), vec![170.0, 178.0, 184.0, 190.0], "y unwrapped");
        assert_eq!(comp(0), vec![170.0, 178.0, -176.0, -170.0], "x untouched");
        assert_eq!(comp(2), vec![170.0, 178.0, -176.0, -170.0], "z untouched");

        let err = CleanupOp::Tool {
            tool: CleanupTool::Smooth,
            span: None,
        }
        .run(&mut angles, 3)
        .expect_err("component 3 is out of range for vec3");
        assert_eq!(err.code, "curve_cleanup_bad_param");
    }
}
