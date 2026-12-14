// SPDX-License-Identifier: MPL-2.0
//! Deterministic terrain ray marching and sphere/shape segment-entry queries (spec 142 § 5).
//!
//! All arithmetic stays within Strict rules (`+ - * /`, IEEE comparisons, portable `det_min` /
//! `det_max`, and square roots through [`PortableTrig`]). Every query takes `&self` or plain
//! values, mutates no saved state, and gives identical results at any worker count.
//!
//! # Exact operation order
//!
//! Every value is an `f32` and every operation is one IEEE operation; sums are left associated.
//! A game that needs the same bits from its own numbers evaluates them in this order.
//!
//! * `dot3(a, b) = (a[0] * b[0] + a[1] * b[1]) + a[2] * b[2]`.
//! * `add3(a, b)`, `sub3(a, b)` and `scale3(a, s)` work per axis: `a[i] + b[i]`, `a[i] - b[i]`,
//!   `a[i] * s`.
//! * A point of the segment `p0 + t * d` is `add3(p0, scale3(d, t))`: multiply, then add, per axis.
//! * A square root is [`DetMath::sqrt`] on [`PortableTrig`]: the correctly rounded IEEE root with
//!   a canonical NaN, the same bits on every target.
//! * [`terrain_entry`] and the terrain part of the layered solid entry share the march order
//!   written on [`RayMarchParams`].
//! * [`sphere_entry`] states its own order.

use crate::det_math::{DetMath, PortableTrig};
use crate::float::det_max;
use crate::geom::TerrainHeight;
use crate::geom::tris::LayeredGroundParams;
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Parameters controlling step-and-bisect ray marches over a [`TerrainHeight`] surface.
///
/// # Exact operation order
///
/// For the segment `p0 + t * d` (`t` in `[0, 1]`), in single `f32` operations:
///
/// 1. **Accepted step.** A `step` that is not finite or not strictly positive makes every march
///    return `None` before any surface sample is taken.
/// 2. **Sample count.** `len = sqrt(dot3(d, d))`; `raw = ceil(len / step) as usize` (the `f32`
///    ceiling, then a saturating cast); `cap = max(max_steps as usize, 1)`;
///    `steps = clamp(raw, 1, cap)`. `max_steps` caps the count, so when `raw` exceeds it the
///    samples are `len / steps` apart, which is more than `step`: `step` is the spacing the march
///    aims at, not a guaranteed maximum.
/// 3. **Sample parameter.** Sample `k` (`1..=steps`) sits at `t = k as f32 / steps as f32`. The end
///    of the segment (`k == steps`, `t = 1`) is always sampled; the start is handled by step 6.
/// 4. **Peak skipping.** `peak = max(peak_run, 1)`. Runs start at `i = 1` and end at
///    `j = min(i + peak - 1, steps)`; the indices are computed in `u64`, so no accepted `peak_run`
///    or `max_steps` overflows. When [`TerrainHeight::above_run`] is `true` for
///    `(p0, d, i, j, steps)`, the run is skipped whole: the previous sample parameter becomes
///    `j as f32 / steps as f32` and the next run starts at `j + 1`. The skip is conservative and
///    never changes the returned bits.
/// 5. **Crossing and bisection.** A sample is *below* when its height is strictly under the surface
///    height under it (touching is not a crossing). At the first sample `t` that is below, with
///    `lo` the previous sample parameter (`0.0` before the first sample) and `hi = t`, `refine`
///    rounds run: `mid = 0.5 * (lo + hi)`; a below `mid` moves `hi = mid`, otherwise `lo = mid`.
///    The answer is `hi` after exactly `refine` rounds.
/// 6. **Start.** [`terrain_entry`] returns `Some(0.0)` when the start point is already below.
///
/// `max_steps`, `refine` and `peak_run` are `u32`, so every accepted value is stored and hashed
/// with the same bits on every target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayMarchParams {
    /// Sample spacing the march aims at, metres: the segment takes `ceil(length / step)` samples
    /// unless `max_steps` caps them. Must be finite and strictly positive.
    pub step: f32,
    /// Cap on the samples taken per segment (clamped to at least 1).
    pub max_steps: u32,
    /// Binary-search refinement iterations once a crossing interval is found.
    pub refine: u32,
    /// Number of consecutive samples [`TerrainHeight::above_run`] may skip together (clamped to at
    /// least 1). Every `u32` value is accepted, stored and hashed exactly.
    pub peak_run: u32,
    /// Squared-length cutoff for normalizing a ray direction. A direction whose squared length is
    /// not strictly greater than this is rejected, so [`terrain_ray_height`] and the layered
    /// `terrain_ray_with_params` return `None`. Must be finite and at least `0.0`; a NaN cutoff
    /// rejects every direction. Regia default `1e-12`.
    pub min_dir_len2: f32,
}

impl RayMarchParams {
    /// Neutral engine defaults matching [`LayeredGroundParams::REGIA`].
    pub const REGIA: RayMarchParams = RayMarchParams {
        step: LayeredGroundParams::REGIA.shot_step,
        max_steps: LayeredGroundParams::REGIA.shot_max_steps,
        refine: LayeredGroundParams::REGIA.shot_refine,
        peak_run: 16,
        min_dir_len2: 1e-12,
    };
}

impl Default for RayMarchParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl From<LayeredGroundParams> for RayMarchParams {
    /// Take the step, step cap and refinement from `p`; `peak_run` and `min_dir_len2` are
    /// [`RayMarchParams::REGIA`], because `LayeredGroundParams` has no field for them.
    #[inline]
    fn from(p: LayeredGroundParams) -> Self {
        Self {
            step: p.shot_step,
            max_steps: p.shot_max_steps,
            refine: p.shot_refine,
            peak_run: Self::REGIA.peak_run,
            min_dir_len2: Self::REGIA.min_dir_len2,
        }
    }
}

impl StateHash for RayMarchParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.step.hash_into(mix);
        mix.u64(u64::from(self.max_steps));
        mix.u64(u64::from(self.refine));
        mix.u64(u64::from(self.peak_run));
        self.min_dir_len2.hash_into(mix);
    }
}

impl DetState for RayMarchParams {
    const STATE_TAG: [u8; 8] = *b"raymparm";
    /// Version 2 adds `min_dir_len2` and stores `peak_run` as a `u32`; a version 1 snapshot is
    /// refused with `bad_version`.
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.step);
        w.u32(self.max_steps);
        w.u32(self.refine);
        w.u32(self.peak_run);
        w.f32(self.min_dir_len2);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            step: r.f32()?,
            max_steps: r.u32()?,
            refine: r.u32()?,
            peak_run: r.u32()?,
            min_dir_len2: r.f32()?,
        })
    }
}

/// Whether `step` is an accepted march step (finite and strictly positive).
#[inline]
fn valid_step(step: f32) -> bool {
    step.is_finite() && step > 0.0
}

/// Earliest parameter `t` in `[0, 1]` where the segment `p0 + t * d` touches the sphere centered
/// at `centre` with radius `radius`, or `None` if it misses.
///
/// A segment starting inside or on the sphere (`|p0 - centre|² <= radius²`) returns `Some(0.0)`.
/// Negative radii behave identically to their absolute value because `radius` is squared.
///
/// Exact order, all `f32`: `m = sub3(p0, centre)`; `c = dot3(m, m) - radius * radius` (the product
/// first, then the subtraction); `c <= 0.0` answers `Some(0.0)`; `a = dot3(d, d)`;
/// `b = dot3(m, d)`; `a <= 0.0 || b >= 0.0` answers `None`; the discriminant `disc = b * b - a * c`
/// (each product first, then the subtraction); `disc < 0.0` answers `None`; the near root is
/// `t = (-b - sqrt(disc)) / a` (negate `b`, subtract the root, then divide); `t <= 1.0` answers
/// `Some(max(t, 0.0))`, otherwise `None`.
#[must_use]
pub fn sphere_entry(p0: [f32; 3], d: [f32; 3], centre: [f32; 3], radius: f32) -> Option<f32> {
    let m = sub3(p0, centre);
    let c = dot3(m, m) - radius * radius;
    if c <= 0.0 {
        return Some(0.0);
    }
    let a = dot3(d, d);
    let b = dot3(m, d);
    if a <= 0.0 || b >= 0.0 {
        return None;
    }
    let disc = b * b - a * c;
    if disc < 0.0 {
        return None;
    }
    let t = (-b - DetMath::sqrt(&PortableTrig, disc)) / a;
    if t <= 1.0 { Some(det_max(t, 0.0)) } else { None }
}

/// Shapes supporting padded swept-segment entry queries along `p0 + t * d` (`t` in `[0, 1]`).
pub trait ShapeEntry {
    /// Earliest parameter `t` in `[0, 1]` where `p0 + t * d` enters the shape padded by `pad`
    /// metres, or `None` when the segment misses. A segment starting inside returns `Some(0.0)`.
    fn entry(&self, p0: [f32; 3], d: [f32; 3], pad: f32) -> Option<f32>;
}

/// A sphere shape at `centre` with `radius` (metres) implementing [`ShapeEntry`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntrySphere {
    /// World-space sphere centre `[x, y, z]`, metres.
    pub centre: [f32; 3],
    /// Sphere radius, metres.
    pub radius: f32,
}

impl ShapeEntry for EntrySphere {
    #[inline]
    fn entry(&self, p0: [f32; 3], d: [f32; 3], pad: f32) -> Option<f32> {
        sphere_entry(p0, d, self.centre, self.radius + pad)
    }
}

impl StateHash for EntrySphere {
    fn hash_into(&self, mix: &mut Mix) {
        self.centre.hash_into(mix);
        self.radius.hash_into(mix);
    }
}

impl DetState for EntrySphere {
    const STATE_TAG: [u8; 8] = *b"entsph\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.centre[0]);
        w.f32(self.centre[1]);
        w.f32(self.centre[2]);
        w.f32(self.radius);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            centre: [r.f32()?, r.f32()?, r.f32()?],
            radius: r.f32()?,
        })
    }
}

/// Earliest parameter `t` in `[0, 1]` where the segment `p0 + t * d` enters `shape` padded by
/// `pad` metres, or `None` if it misses.
#[inline]
#[must_use]
pub fn shape_entry<S: ShapeEntry + ?Sized>(shape: &S, p0: [f32; 3], d: [f32; 3], pad: f32) -> Option<f32> {
    shape.entry(p0, d, pad)
}

/// The step-and-bisect march shared by [`terrain_entry`] and the layered solid entry, in the
/// operation order of [`RayMarchParams`].
///
/// `below(t)` reports that the point at `t` is under the surface; `skip_run(i, j, steps)` reports
/// that the samples `i..=j` stay above every surface sample under them; `keep_going(t)` is asked
/// after each sample that is not below, and `false` ends the march with `None` (the segment left
/// the surface's domain). The march returns the bisected parameter of the first sample that is
/// below, or `None`.
pub(crate) fn march_step_bisect<FB, FS, FK>(
    d: [f32; 3],
    params: RayMarchParams,
    mut below: FB,
    mut skip_run: FS,
    mut keep_going: FK,
) -> Option<f32>
where
    FB: FnMut(f32) -> bool,
    FS: FnMut(usize, usize, usize) -> bool,
    FK: FnMut(f32) -> bool,
{
    if !valid_step(params.step) {
        return None;
    }
    let len = DetMath::sqrt(&PortableTrig, dot3(d, d));
    let raw_steps = (len / params.step).ceil() as usize;
    let max_steps = (params.max_steps as usize).max(1);
    let steps = raw_steps.clamp(1, max_steps) as u64;
    let peak = u64::from(params.peak_run.max(1));
    let mut prev = 0.0f32;
    let mut i: u64 = 1;
    while i <= steps {
        let j = (i + peak - 1).min(steps);
        let (steps_us, i_us, j_us) = (steps as usize, i as usize, j as usize);
        if skip_run(i_us, j_us, steps_us) {
            prev = j as f32 / steps as f32;
            i = j + 1;
            continue;
        }
        for k in i..=j {
            let t = k as f32 / steps as f32;
            if below(t) {
                let (mut lo, mut hi) = (prev, t);
                for _ in 0..params.refine {
                    let mid = 0.5 * (lo + hi);
                    if below(mid) {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                return Some(hi);
            }
            if !keep_going(t) {
                return None;
            }
            prev = t;
        }
        i = j + 1;
    }
    None
}

/// Earliest parameter `t` in `[0, 1]` where the segment `p0 + t * d` first goes below `terrain`
/// (flat ground at `y = 0` when `terrain` is `None`), or `None` if the segment stays above ground.
///
/// Uses [`TerrainHeight::above_run`] to skip runs of steps that stay conservatively above every
/// height sample under them, then refines the first crossing interval by bisection for
/// `params.refine` rounds. Returns `None` when `params.step` is not finite or not positive. The
/// sample order is the "Exact operation order" of [`RayMarchParams`].
#[must_use]
pub fn terrain_entry<T: TerrainHeight + ?Sized>(
    terrain: Option<&T>,
    p0: [f32; 3],
    d: [f32; 3],
    params: RayMarchParams,
) -> Option<f32> {
    if !valid_step(params.step) {
        return None;
    }
    let below = |t: f32| {
        let p = add3(p0, scale3(d, t));
        match terrain {
            None => p[1] < 0.0,
            Some(g) => g.height(p[0], p[2]).is_some_and(|h| p[1] < h),
        }
    };
    if below(0.0) {
        return Some(0.0);
    }
    let skip_run =
        |i: usize, j: usize, steps: usize| terrain.is_some_and(|g| g.above_run(p0, d, i, j, steps));
    march_step_bisect(d, params, below, skip_run, |_| true)
}

/// Raycast from `origin` along `direction` (normalized internally) up to `range` metres against a
/// [`TerrainHeight`] surface alone (flat `y = 0` when `terrain` is `None`).
///
/// Returns `Some((distance, point))` on hit, or `None` when clear or when `origin`, `direction`,
/// `range` or the scaled segment is non-finite, `range <= 0`, or the squared length of `direction`
/// is not greater than `params.min_dir_len2`. The direction is scaled, never required to be unit:
/// `[2, 0, 0]` and `[1, 0, 0]` describe the same ray.
///
/// Exact order: `d = normalize_ray_segment(origin, direction, range, params.min_dir_len2)`;
/// `t = terrain_entry(terrain, origin, d, params)`; `distance = t * range`;
/// `point = add3(origin, scale3(d, t))`.
#[must_use]
pub fn terrain_ray_height<T: TerrainHeight + ?Sized>(
    terrain: Option<&T>,
    origin: [f32; 3],
    direction: [f32; 3],
    range: f32,
    params: RayMarchParams,
) -> Option<(f32, [f32; 3])> {
    let d = normalize_ray_segment(origin, direction, range, params.min_dir_len2)?;
    let t = terrain_entry(terrain, origin, d, params)?;
    let distance = t * range;
    let point = add3(origin, scale3(d, t));
    (distance.is_finite() && point.iter().all(|v| v.is_finite())).then_some((distance, point))
}

/// Validate `origin`, `direction` and `range`, normalize `direction` and return the segment vector
/// `unit(direction) * range`.
///
/// Exact order, all `f32`: reject unless `range` is finite and `> 0.0` and every component of
/// `origin` and `direction` is finite; `len2 = dot3(direction, direction)`; reject unless `len2`
/// is finite and `len2 > min_dir_len2`; `unit = scale3(direction, 1.0 / sqrt(len2))`;
/// `d = scale3(unit, range)`; reject unless every component of `d` is finite and `dot3(d, d)` is
/// finite.
#[inline]
pub(crate) fn normalize_ray_segment(
    origin: [f32; 3],
    direction: [f32; 3],
    range: f32,
    min_dir_len2: f32,
) -> Option<[f32; 3]> {
    if !(range.is_finite() && range > 0.0)
        || !origin.iter().all(|v| v.is_finite())
        || !direction.iter().all(|v| v.is_finite())
    {
        return None;
    }
    let len2 = dot3(direction, direction);
    if !(len2.is_finite() && len2 > min_dir_len2) {
        return None;
    }
    let unit = scale3(direction, 1.0 / DetMath::sqrt(&PortableTrig, len2));
    let d = scale3(unit, range);
    if !d.iter().all(|v| v.is_finite()) || !dot3(d, d).is_finite() {
        return None;
    }
    Some(d)
}

#[cfg(test)]
mod tests {
    use super::{RayMarchParams, normalize_ray_segment, terrain_entry};
    use crate::geom::TerrainHeight;
    use crate::geom::height::HeightGrid;
    use crate::hash::StateHash;
    use crate::state::{self, DetState, DetWriter};
    use core::cell::Cell;

    #[test]
    fn ray_march_params_round_trip_extremes() {
        let extremes = [
            RayMarchParams {
                peak_run: u32::MAX,
                max_steps: u32::MAX,
                refine: u32::MAX,
                min_dir_len2: 0.0,
                step: f32::MIN_POSITIVE,
            },
            RayMarchParams {
                peak_run: 1,
                max_steps: 0,
                refine: 0,
                min_dir_len2: f32::MAX,
                step: f32::MAX,
            },
        ];
        for params in extremes {
            let bytes = state::snapshot(&params, 3).expect("snap");
            let (_, back): (u64, RayMarchParams) = state::restore(&bytes).expect("restore");
            assert_eq!(params, back);
            assert_eq!(params.state_hash(), back.state_hash());
        }
    }

    #[test]
    fn version_one_snapshot_is_refused() {
        // The version 1 layout: step, max_steps, refine and peak_run as a `u32`.
        let mut body = DetWriter::new();
        body.f32(2.0);
        body.u32(1024);
        body.u32(10);
        body.u32(16);
        let bytes =
            state::frame(state::SnapshotKind::State, RayMarchParams::STATE_TAG, 1, 0, body).expect("frame");
        let err = state::restore::<RayMarchParams>(&bytes).expect_err("version 1 must be refused");
        assert_eq!(err.code(), "bad_version");
    }

    #[test]
    fn tiny_direction_is_rejected_by_the_default_cutoff_only() {
        let origin = [0.0, 5.0, 0.0];
        let tiny = [1e-7, 0.0, 0.0];
        let default = RayMarchParams::default();
        assert!(normalize_ray_segment(origin, tiny, 10.0, default.min_dir_len2).is_none());
        assert!(normalize_ray_segment(origin, [1.0, 0.0, 0.0], 10.0, default.min_dir_len2).is_some());
        let lowered = RayMarchParams {
            min_dir_len2: 0.0,
            ..RayMarchParams::default()
        };
        let d = normalize_ray_segment(origin, tiny, 10.0, lowered.min_dir_len2).expect("unit ray");
        assert_eq!(d, [10.0, 0.0, 0.0]);
        assert!(normalize_ray_segment(origin, [0.0; 3], 10.0, 0.0).is_none());
        assert!(normalize_ray_segment(origin, [1.0, 0.0, 0.0], 10.0, f32::NAN).is_none());
    }

    #[test]
    fn largest_peak_run_marches_like_a_small_one() {
        let flat_hit = |params: RayMarchParams| {
            terrain_entry::<HeightGrid>(None, [0.0, 1.0, 0.0], [0.0, -2.0, 0.0], params)
        };
        let huge = RayMarchParams {
            peak_run: u32::MAX,
            ..RayMarchParams::default()
        };
        assert_eq!(
            flat_hit(huge).map(f32::to_bits),
            flat_hit(RayMarchParams::default()).map(f32::to_bits)
        );
        let level = terrain_entry::<HeightGrid>(None, [0.0, 1.0, 0.0], [1.0, 0.0, 0.0], huge);
        assert!(level.is_none());
    }

    /// Flat ground at `y = 0` that counts its height reads.
    struct CountingFlat {
        reads: Cell<usize>,
    }

    impl TerrainHeight for CountingFlat {
        fn height(&self, _x: f32, _z: f32) -> Option<f32> {
            self.reads.set(self.reads.get() + 1);
            Some(0.0)
        }

        fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
            Some(0.0)
        }

        fn gradient(&self, _x: f32, _z: f32) -> Option<[f32; 2]> {
            Some([0.0, 0.0])
        }
    }

    #[test]
    fn max_steps_caps_the_samples_so_the_spacing_exceeds_step() {
        // A level 10 m ray at `step = 2` takes 5 samples; the start read makes 6.
        let full = CountingFlat { reads: Cell::new(0) };
        assert!(
            terrain_entry(
                Some(&full),
                [0.0, 1.0, 0.0],
                [10.0, 0.0, 0.0],
                RayMarchParams::default()
            )
            .is_none()
        );
        assert_eq!(full.reads.get(), 6);
        let capped = CountingFlat { reads: Cell::new(0) };
        let single = RayMarchParams {
            max_steps: 1,
            ..RayMarchParams::default()
        };
        assert!(terrain_entry(Some(&capped), [0.0, 1.0, 0.0], [10.0, 0.0, 0.0], single).is_none());
        assert_eq!(capped.reads.get(), 2);
    }
}
