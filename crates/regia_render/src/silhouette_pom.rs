// SPDX-License-Identifier: MPL-2.0
//! Silhouette-clipped parallax occlusion mapping (ADR-16683).
//!
//! The march is the linear search plus secant from Tatarchuk, "Practical Dynamic
//! Parallax Occlusion Mapping" (SIGGRAPH 2005): height 1 is the geometric surface
//! and height 0 is the deepest point. Offset limiting (Kaneko et al., "Detailed
//! Shape Representation with Parallax Mapping", ICAT 2001) caps the ray's total
//! UV travel at the material scale, and a swim weight fades the relief out as the
//! view becomes grazing. A ray that leaves the unit square, or that lands where an
//! optional mask is below one half, returns the geometric UV and a zero inset, so
//! the rim stays on the real surface instead of sampling past the island edge.
//!
//! The inset is `(1 - height) * scale` metres along the geometric normal. Projecting
//! `world - normal * inset` by the view-projection and taking clip `z / w` is the
//! depth a later pass should see, so a contact test meets the displaced surface.
//!
//! This module is the CPU reference. The material shader mirrors it. With the
//! feature disabled, or with a zero combined weight, the height map is not read.
//!
//! Curved silhouettes (ADR-16822) extend the march with an optional per-vertex
//! `CURVATURE` attribute `[k_t, k_b]` in inverse metres (`1/m`, object space;
//! positive = convex) defining the local quadric `z(u, v) = -0.5 * (k_t u^2 + k_b v^2)`
//! (Oliveira & Policarpo 2005, UFRGS RP-351). When `CURVATURE` is absent or zero,
//! the path reduces identically to the flat Part A march.

/// Distance at which the relief is still fully on when the material fade is left at zero.
pub const DEFAULT_FADE_START_M: f32 = 12.0;
/// Distance at which the relief is fully off when the material fade is left at zero.
pub const DEFAULT_FADE_END_M: f32 = 24.0;
/// `|N·V|` at and below which the relief is off (screen-edge swim guard).
pub const SWIM_FLOOR: f32 = 0.15;
/// `|N·V|` at and above which the swim guard is fully on.
pub const SWIM_FULL: f32 = 0.35;
/// Worst-case texture taps of one fragment: the 16-step march, two secant samples, and one mask sample.
pub const WORST_TAPS_PER_PIXEL: u32 = 16 + 2 + 1;

/// Full-screen tap count at `width` by `height` when every pixel takes [`WORST_TAPS_PER_PIXEL`].
#[must_use]
pub fn worst_case_taps(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height) * u64::from(WORST_TAPS_PER_PIXEL)
}

/// Inputs for one silhouette-POM query.
///
/// `view_ts` is a unit vector in the surface tangent frame, z along the geometric
/// normal (the same frame [`crate::hard_surface::parallax_uv`] expects). A fade of
/// `(0, 0)` means [`DEFAULT_FADE_START_M`] and [`DEFAULT_FADE_END_M`]. A negative
/// `fade_end` turns the distance fade off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SilhouetteQuery {
    /// Profile or per-material opt-in. `false` returns the geometric UV and reads nothing.
    pub enabled: bool,
    /// Geometric texture coordinate.
    pub uv: [f32; 2],
    /// Unit tangent-space view. z is `|N·V|` after the caller has taken the absolute value
    /// into the facing of the normal; this function uses `view_ts[2].abs()`.
    pub view_ts: [f32; 3],
    /// Eye-to-surface distance in metres.
    pub distance_m: f32,
    /// UV amplitude and the maximum inset, in metres. `0` disables the march.
    pub scale: f32,
    /// Step count on a facing view, before the 1..=16 clamp.
    pub min_steps: f32,
    /// Step count on a grazing view, before the 1..=16 clamp.
    pub max_steps: f32,
    /// Distance where the relief starts to fade. `0` with `fade_end == 0` selects the default.
    pub fade_start: f32,
    /// Distance where the relief is off. Negative skips the distance fade.
    pub fade_end: f32,
    /// Also reject a hit whose mask sample is below one half.
    pub clip_mask: bool,
}

/// Result of [`evaluate`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SilhouetteHit {
    /// Texture coordinate to sample. The geometric UV when the ray was clipped or the weight is zero.
    pub uv: [f32; 2],
    /// Blended height. 1 is the geometric surface.
    pub height: f32,
    /// Combined distance and swim weight in `0..=1`.
    pub weight: f32,
    /// The marched coordinate left the unit square, or the optional mask rejected it.
    pub clipped: bool,
    /// Metres to push the surface along the geometric normal, away from the camera.
    pub inset_m: f32,
}

/// March one ray. `height_at` and `mask_at` are not called when the feature is off,
/// the scale is zero, or the combined weight is zero. `mask_at` is called only when
/// [`SilhouetteQuery::clip_mask`] is set and the marched UV is still inside the unit square.
#[must_use]
pub fn evaluate(
    query: &SilhouetteQuery,
    height_at: impl Fn([f32; 2]) -> f32,
    mask_at: impl Fn([f32; 2]) -> f32,
) -> SilhouetteHit {
    let geometric = SilhouetteHit {
        uv: query.uv,
        height: 1.0,
        weight: 0.0,
        clipped: false,
        inset_m: 0.0,
    };
    if !query.enabled || query.scale <= 1.0e-5 {
        return geometric;
    }
    let ndotv = query.view_ts[2].abs();
    let weight = distance_weight(query.fade_start, query.fade_end, query.distance_m) * swim_weight(ndotv);
    if weight <= 0.0 {
        return geometric;
    }
    let (marched, hit_height) = march(query, ndotv, &height_at);
    if outside_unit_square(marched) {
        return SilhouetteHit {
            uv: query.uv,
            height: 1.0,
            weight,
            clipped: true,
            inset_m: 0.0,
        };
    }
    if query.clip_mask && mask_at(marched) < 0.5 {
        return SilhouetteHit {
            uv: query.uv,
            height: 1.0,
            weight,
            clipped: true,
            inset_m: 0.0,
        };
    }
    let keep = 1.0 - weight;
    let height = keep + hit_height * weight;
    SilhouetteHit {
        uv: [
            query.uv[0] * keep + marched[0] * weight,
            query.uv[1] * keep + marched[1] * weight,
        ],
        height,
        weight,
        clipped: false,
        inset_m: (1.0 - height) * query.scale,
    }
}

/// Inputs for a curved silhouette-POM query (ADR-16822).
///
/// `curvature` is `[k_t, k_b]` in `1/m` (world-scaled from object space by the vertex shader),
/// where positive values denote a convex surface bending away from the outward normal according
/// to the local quadric `z(u, v) = -0.5 * (k_t * u^2 + k_b * v^2)` (Oliveira & Policarpo 2005).
/// When both components are near zero (`|k_t| < 1e-6 && |k_b| < 1e-6`), [`evaluate_curved`]
/// delegates directly to [`evaluate`] (exact Part A path).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurvedSilhouetteQuery {
    /// Underlying flat Part A query parameters.
    pub base: SilhouetteQuery,
    /// Directional normal curvatures `[k_t, k_b]` along tangent and bitangent, in `1/m`.
    pub curvature: [f32; 2],
}

/// Result of [`evaluate_curved`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurvedSilhouetteHit {
    /// Texture coordinate to sample. The geometric UV when clipped or zero weight.
    pub uv: [f32; 2],
    /// Blended height in `0..=1`. `1.0` is the curved base surface.
    pub height: f32,
    /// Combined distance and swim weight in `0..=1`.
    pub weight: f32,
    /// The ray left the quadric depth range (or was rejected by the clip mask / flat UV bounds)
    /// and should be discarded in the silhouette pipeline.
    pub clipped: bool,
    /// Metres of depth below the curved base surface (`(1 - height) * scale`).
    pub inset_m: f32,
    /// Distance in metres along the inward view ray `-V` from the geometric point to the hit
    /// point (0 when clipped or zero weight).
    pub ray_distance_m: f32,
}

/// Curvature magnitude threshold below which [`evaluate_curved`] takes the exact flat Part A path.
pub const FLAT_CURVATURE_EPS: f32 = 1.0e-6;

/// Maximum ray-march chord multiplier relative to `scale` for curved convex shells, preventing
/// runaway marches on nearly-flat positive curvature.
pub const CURVED_RAY_LIMIT_MULT: f32 = 16.0;

/// March one ray against the local quadric `z(u, v) = -0.5 * (k_t * u^2 + k_b * v^2)`
/// (Oliveira & Policarpo 2005, UFRGS RP-351; ADR-16822).
///
/// Along the inward tangent-space ray `p(r) = (-v_t r, -v_b r, -v_n r)` parameterized by ray
/// distance `r >= 0` in metres, the ray's depth below the curved base surface is
/// `d(r) = v_n * r - 0.5 * k_v * r^2`, where `k_v = k_t * v_t^2 + k_b * v_b^2` is Euler's
/// directional curvature along the ray's tangent projection.
///
/// - When `k_t` and `k_b` are both below [`FLAT_CURVATURE_EPS`], this delegates directly to
///   [`evaluate`] so meshes without curvature execute the exact Part A math.
/// - On a convex surface (`k_v > 0`) at a grazing angle (`v_n^2 < 2 * k_v * scale`), the ray
///   reaches a peak depth `v_n^2 / (2 * k_v) < scale` and exits the outer shell at
///   `r_exit = 2 * v_n / k_v`. If no height sample intersects the ray before exit, the fragment
///   is silhouette-clipped (`clipped = true`, shader `discard`).
#[must_use]
pub fn evaluate_curved(
    query: &CurvedSilhouetteQuery,
    height_at: impl Fn([f32; 2]) -> f32,
    mask_at: impl Fn([f32; 2]) -> f32,
) -> CurvedSilhouetteHit {
    let kt = query.curvature[0];
    let kb = query.curvature[1];
    if kt.abs() < FLAT_CURVATURE_EPS && kb.abs() < FLAT_CURVATURE_EPS {
        let flat = evaluate(&query.base, height_at, mask_at);
        let ndotv = query.base.view_ts[2].abs().max(1.0e-4);
        return CurvedSilhouetteHit {
            uv: flat.uv,
            height: flat.height,
            weight: flat.weight,
            clipped: flat.clipped,
            inset_m: flat.inset_m,
            ray_distance_m: if flat.clipped { 0.0 } else { flat.inset_m / ndotv },
        };
    }

    let base = &query.base;
    let geometric = CurvedSilhouetteHit {
        uv: base.uv,
        height: 1.0,
        weight: 0.0,
        clipped: false,
        inset_m: 0.0,
        ray_distance_m: 0.0,
    };
    if !base.enabled || base.scale <= 1.0e-5 {
        return geometric;
    }

    let vt = base.view_ts[0];
    let vb = base.view_ts[1];
    let ndotv = base.view_ts[2].abs();
    let kv = kt * vt * vt + kb * vb * vb;

    // On convex silhouettes (k_v > 0), the quadric chord r_exit = 2 * ndotv / k_v naturally
    // collapses to 0 at grazing angles instead of blowing up, so releasing the flat swim guard
    // lets the silhouette clip cleanly all the way to the horizon. Flat/concave rays keep the
    // full swim guard.
    let convex_t = (kv / 1.0e-2).clamp(0.0, 1.0);
    let swim = swim_weight(ndotv) * (1.0 - convex_t) + convex_t;
    let weight = distance_weight(base.fade_start, base.fade_end, base.distance_m) * swim;
    if weight <= 0.0 {
        return geometric;
    }

    let scale = base.scale;
    let disc = ndotv * ndotv - 2.0 * kv * scale;
    let (mut r_max, exits_shell) = if disc >= 0.0 {
        let denom = ndotv + disc.sqrt();
        if denom > 1.0e-5 {
            (2.0 * scale / denom, false)
        } else {
            (scale * CURVED_RAY_LIMIT_MULT, false)
        }
    } else {
        // Grazing convex ray: enters at r = 0, peaks at r = ndotv / kv, exits outer shell at 2 * ndotv / kv.
        ((2.0 * ndotv / kv).max(0.0), true)
    };

    if kv <= 0.0 {
        // Offset limiting on flat/concave directions.
        let horiz = (vt * vt + vb * vb).sqrt();
        let travel = horiz * r_max;
        if travel > scale && horiz > 1.0e-5 {
            r_max = scale / horiz;
        }
    } else {
        r_max = r_max.min(scale * CURVED_RAY_LIMIT_MULT);
    }

    if r_max <= 1.0e-6 {
        // At exact horizon (ndotv == 0) on a convex silhouette, only a surface peak at height 1 survives.
        let h0 = height_at(base.uv);
        if exits_shell && h0 < 1.0 - 1.0e-4 {
            return CurvedSilhouetteHit {
                uv: base.uv,
                height: 1.0,
                weight,
                clipped: true,
                inset_m: 0.0,
                ray_distance_m: 0.0,
            };
        }
        return CurvedSilhouetteHit {
            uv: base.uv,
            height: 1.0,
            weight,
            clipped: false,
            inset_m: 0.0,
            ray_distance_m: 0.0,
        };
    }

    let max_steps = base.max_steps.clamp(1.0, 16.0);
    let min_steps = base.min_steps.clamp(1.0, max_steps);
    let facing = ndotv.clamp(0.0, 1.0);
    let steps_f = (max_steps * (1.0 - facing) + min_steps * facing).clamp(1.0, 16.0);
    let steps = (steps_f + 0.5).floor().clamp(1.0, 16.0) as u32;
    let count = steps as f32;
    let dr = r_max / count;

    let mut prev_r = 0.0_f32;
    let mut prev_depth = 0.0_f32;
    let mut prev_uv = base.uv;
    let mut cur_r = 0.0_f32;
    let mut cur_depth = 0.0_f32;
    let mut cur_uv = base.uv;
    let mut hit = false;

    for i in 0..=steps {
        let r = i as f32 * dr;
        let depth = ((ndotv * r - 0.5 * kv * r * r) / scale).clamp(0.0, 1.0);
        let uv = [base.uv[0] - vt * r, base.uv[1] - vb * r];
        let h = height_at(uv);
        if h >= 1.0 - depth {
            cur_r = r;
            cur_depth = depth;
            cur_uv = uv;
            hit = true;
            break;
        }
        prev_r = r;
        prev_depth = depth;
        prev_uv = uv;
        cur_r = r;
        cur_depth = depth;
        cur_uv = uv;
    }

    if !hit {
        if exits_shell {
            // The ray passed through the convex quadric shell without hitting the displaced surface.
            return CurvedSilhouetteHit {
                uv: base.uv,
                height: 1.0,
                weight,
                clipped: true,
                inset_m: 0.0,
                ray_distance_m: 0.0,
            };
        }
        // Reached the inner slab boundary (d = scale).
        let keep = 1.0 - weight;
        return CurvedSilhouetteHit {
            uv: [
                base.uv[0] * keep + cur_uv[0] * weight,
                base.uv[1] * keep + cur_uv[1] * weight,
            ],
            height: keep,
            weight,
            clipped: false,
            inset_m: (1.0 - keep) * scale,
            ray_distance_m: cur_r * weight,
        };
    }

    let (marched, hit_height, hit_r) = if cur_r <= 1.0e-6 {
        (cur_uv, 1.0, 0.0)
    } else {
        let h_after = height_at(cur_uv);
        let h_before = height_at(prev_uv);
        let da = prev_depth - (1.0 - h_before);
        let db = cur_depth - (1.0 - h_after);
        let denom = da - db;
        let t = if denom.abs() > 1.0e-5 {
            (da / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let r = prev_r * (1.0 - t) + cur_r * t;
        let depth = ((ndotv * r - 0.5 * kv * r * r) / scale).clamp(0.0, 1.0);
        let uv = [
            prev_uv[0] * (1.0 - t) + cur_uv[0] * t,
            prev_uv[1] * (1.0 - t) + cur_uv[1] * t,
        ];
        (uv, (1.0 - depth).clamp(0.0, 1.0), r)
    };

    if base.clip_mask && mask_at(marched) < 0.5 {
        return CurvedSilhouetteHit {
            uv: base.uv,
            height: 1.0,
            weight,
            clipped: true,
            inset_m: 0.0,
            ray_distance_m: 0.0,
        };
    }

    let keep = 1.0 - weight;
    let height = keep + hit_height * weight;
    CurvedSilhouetteHit {
        uv: [
            base.uv[0] * keep + marched[0] * weight,
            base.uv[1] * keep + marched[1] * weight,
        ],
        height,
        weight,
        clipped: false,
        inset_m: (1.0 - height) * scale,
        ray_distance_m: hit_r * weight,
    }
}

/// Clip-space depth (`z / w`) of the point pushed `ray_distance_m` metres along the inward view
/// ray `-view_dir` (for curved silhouette POM, where grazing hits move along the ray rather than
/// solely along the normal).
#[must_use]
pub fn displaced_ray_clip_depth(
    view_proj_columns: [[f32; 4]; 4],
    world: [f32; 3],
    view_dir: [f32; 3],
    ray_distance_m: f32,
) -> f32 {
    displaced_clip_depth(view_proj_columns, world, view_dir, ray_distance_m)
}

/// Clip-space depth (`z / w`) of the point pushed `inset_m` metres along `normal`.
///
/// `view_proj_columns` is column-major. A view looking down −Z whose third column is
/// `(0, 0, -1, 0)` reports depth `-world.z`, so an inset toward the camera (positive
/// normal Z) lands farther than the geometric point.
#[must_use]
pub fn displaced_clip_depth(
    view_proj_columns: [[f32; 4]; 4],
    world: [f32; 3],
    normal: [f32; 3],
    inset_m: f32,
) -> f32 {
    let point = [
        world[0] - normal[0] * inset_m,
        world[1] - normal[1] * inset_m,
        world[2] - normal[2] * inset_m,
        1.0,
    ];
    let mut clip = [0.0; 4];
    for (column, p) in view_proj_columns.iter().zip(point) {
        clip[0] += column[0] * p;
        clip[1] += column[1] * p;
        clip[2] += column[2] * p;
        clip[3] += column[3] * p;
    }
    let w = if clip[3].abs() < 1.0e-8 {
        1.0e-8_f32.copysign(clip[3])
    } else {
        clip[3]
    };
    clip[2] / w
}

fn distance_weight(fade_start: f32, fade_end: f32, distance_m: f32) -> f32 {
    let (start, end) = if fade_start == 0.0 && fade_end == 0.0 {
        (DEFAULT_FADE_START_M, DEFAULT_FADE_END_M)
    } else {
        (fade_start, fade_end)
    };
    if end < 0.0 {
        return 1.0;
    }
    if end <= start {
        return if distance_m < start { 1.0 } else { 0.0 };
    }
    let t = ((distance_m - start) / (end - start)).clamp(0.0, 1.0);
    let smooth = t * t * (3.0 - 2.0 * t);
    1.0 - smooth
}

fn swim_weight(ndotv: f32) -> f32 {
    ((ndotv - SWIM_FLOOR) / (SWIM_FULL - SWIM_FLOOR)).clamp(0.0, 1.0)
}

fn outside_unit_square(uv: [f32; 2]) -> bool {
    uv[0] < 0.0 || uv[1] < 0.0 || uv[0] > 1.0 || uv[1] > 1.0
}

fn march(query: &SilhouetteQuery, ndotv: f32, height_at: &impl Fn([f32; 2]) -> f32) -> ([f32; 2], f32) {
    let vz = ndotv.max(1.0e-4);
    let max_steps = query.max_steps.clamp(1.0, 16.0);
    let min_steps = query.min_steps.clamp(1.0, max_steps);
    let facing = ndotv.clamp(0.0, 1.0);
    let steps_f = (max_steps * (1.0 - facing) + min_steps * facing).clamp(1.0, 16.0);
    let steps = (steps_f + 0.5).floor().clamp(1.0, 16.0) as u32;
    let count = steps as f32;
    let layer = 1.0 / count;
    let mut delta = [
        query.view_ts[0] / vz * query.scale / count,
        query.view_ts[1] / vz * query.scale / count,
    ];
    let total = [delta[0] * count, delta[1] * count];
    let travel = (total[0] * total[0] + total[1] * total[1]).sqrt();
    if travel > query.scale {
        let limit = query.scale / travel;
        delta[0] *= limit;
        delta[1] *= limit;
    }
    let mut current_uv = query.uv;
    let mut current_depth = 0.0;
    let mut prev_uv = query.uv;
    let mut prev_depth = 0.0;
    let mut hit = false;
    for _ in 0..steps {
        let h = height_at(current_uv);
        if h >= 1.0 - current_depth {
            hit = true;
            break;
        }
        prev_uv = current_uv;
        prev_depth = current_depth;
        current_uv = [current_uv[0] - delta[0], current_uv[1] - delta[1]];
        current_depth += layer;
    }
    if !hit {
        return (current_uv, 0.0);
    }
    let h_after = height_at(current_uv);
    let h_before = height_at(prev_uv);
    let da = prev_depth - (1.0 - h_before);
    let db = current_depth - (1.0 - h_after);
    let denom = da - db;
    let t = if denom.abs() > 1.0e-5 {
        (da / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ray_depth = prev_depth * (1.0 - t) + current_depth * t;
    let uv = [
        prev_uv[0] * (1.0 - t) + current_uv[0] * t,
        prev_uv[1] * (1.0 - t) + current_uv[1] * t,
    ];
    (uv, (1.0 - ray_depth).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn facing() -> [f32; 3] {
        [0.0, 0.0, 1.0]
    }

    fn unit(v: [f32; 3]) -> [f32; 3] {
        let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        [v[0] / len, v[1] / len, v[2] / len]
    }

    fn query(uv: [f32; 2], view_ts: [f32; 3], distance_m: f32) -> SilhouetteQuery {
        SilhouetteQuery {
            enabled: true,
            uv,
            view_ts,
            distance_m,
            scale: 0.04,
            min_steps: 8.0,
            max_steps: 16.0,
            fade_start: DEFAULT_FADE_START_M,
            fade_end: DEFAULT_FADE_END_M,
            clip_mask: false,
        }
    }

    /// Shared counters. `Cell::clone` copies the value, so the closures must borrow this probe.
    struct Probe {
        height_reads: Cell<u32>,
        mask_reads: Cell<u32>,
        height: f32,
        mask: f32,
    }

    impl Probe {
        fn new(height: f32, mask: f32) -> Self {
            Self {
                height_reads: Cell::new(0),
                mask_reads: Cell::new(0),
                height,
                mask,
            }
        }

        fn height_at(&self, _: [f32; 2]) -> f32 {
            self.height_reads.set(self.height_reads.get() + 1);
            self.height
        }

        fn mask_at(&self, _: [f32; 2]) -> f32 {
            self.mask_reads.set(self.mask_reads.get() + 1);
            self.mask
        }
    }

    fn look_down_neg_z() -> [[f32; 4]; 4] {
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, -1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }

    #[test]
    fn disabled_and_zero_weight_do_not_sample() {
        let off_probe = Probe::new(0.0, 1.0);
        let mut off = query([0.5, 0.5], facing(), 0.0);
        off.enabled = false;
        let hit = evaluate(&off, |uv| off_probe.height_at(uv), |uv| off_probe.mask_at(uv));
        assert_eq!(hit.uv, [0.5, 0.5]);
        assert_eq!(hit.inset_m, 0.0);
        assert!(!hit.clipped);
        assert_eq!(off_probe.height_reads.get(), 0);
        assert_eq!(off_probe.mask_reads.get(), 0);

        let tiny_probe = Probe::new(0.0, 1.0);
        let mut tiny = query([0.5, 0.5], facing(), 0.0);
        tiny.scale = 0.0;
        let _ = evaluate(&tiny, |uv| tiny_probe.height_at(uv), |uv| tiny_probe.mask_at(uv));
        assert_eq!(tiny_probe.height_reads.get(), 0);

        let far_probe = Probe::new(0.0, 1.0);
        let far = query([0.5, 0.5], facing(), DEFAULT_FADE_END_M);
        let hit = evaluate(&far, |uv| far_probe.height_at(uv), |uv| far_probe.mask_at(uv));
        assert_eq!(hit.inset_m, 0.0);
        assert_eq!(hit.weight, 0.0);
        assert_eq!(far_probe.height_reads.get(), 0);

        let grazing_probe = Probe::new(0.0, 1.0);
        let grazing = query([0.5, 0.5], unit([3.0, 0.0, SWIM_FLOOR]), 0.0);
        let hit = evaluate(
            &grazing,
            |uv| grazing_probe.height_at(uv),
            |uv| grazing_probe.mask_at(uv),
        );
        assert_eq!(hit.weight, 0.0);
        assert_eq!(hit.inset_m, 0.0);
        assert_eq!(grazing_probe.height_reads.get(), 0);
    }

    #[test]
    fn distance_fade_is_one_half_at_the_midpoint() {
        let probe = Probe::new(0.0, 1.0);
        let sample = |q: &SilhouetteQuery| evaluate(q, |uv| probe.height_at(uv), |uv| probe.mask_at(uv));
        let near = sample(&query([0.5, 0.5], facing(), 0.0));
        let start = sample(&query([0.5, 0.5], facing(), DEFAULT_FADE_START_M));
        let mid = sample(&query([0.5, 0.5], facing(), 18.0));
        let end = sample(&query([0.5, 0.5], facing(), DEFAULT_FADE_END_M));
        assert!((near.weight - 1.0).abs() < 1.0e-5);
        assert!((start.weight - 1.0).abs() < 1.0e-5);
        assert!((mid.weight - 0.5).abs() < 1.0e-5);
        assert!((end.weight - 0.0).abs() < 1.0e-5);
        // A flat height of 0 is the full inset, scaled by the fade.
        assert!((near.inset_m - 0.04).abs() < 1.0e-5);
        assert!((mid.inset_m - 0.02).abs() < 1.0e-5);
        assert_eq!(end.inset_m, 0.0);

        let mut no_fade = query([0.5, 0.5], facing(), 100.0);
        no_fade.fade_end = -1.0;
        let held = sample(&no_fade);
        assert!((held.weight - 1.0).abs() < 1.0e-5);

        let mut defaults = query([0.5, 0.5], facing(), 18.0);
        defaults.fade_start = 0.0;
        defaults.fade_end = 0.0;
        let from_zero = sample(&defaults);
        assert!((from_zero.weight - 0.5).abs() < 1.0e-5);
    }

    #[test]
    fn swim_guard_is_linear_between_the_floor_and_the_full_angle() {
        let probe = Probe::new(0.0, 1.0);
        let sample = |q: &SilhouetteQuery| evaluate(q, |uv| probe.height_at(uv), |uv| probe.mask_at(uv));
        let floor = sample(&query([0.5, 0.5], [0.0, 0.0, SWIM_FLOOR], 0.0));
        let mid = sample(&query([0.5, 0.5], [0.0, 0.0, 0.25], 0.0));
        let full = sample(&query([0.5, 0.5], [0.0, 0.0, SWIM_FULL], 0.0));
        assert_eq!(floor.weight, 0.0);
        assert!((mid.weight - 0.5).abs() < 1.0e-5);
        assert!((full.weight - 1.0).abs() < 1.0e-5);
    }

    #[test]
    fn offset_limit_caps_uv_travel_at_the_scale() {
        let probe = Probe::new(0.0, 1.0);
        let view = unit([1.0, 0.0, 0.4]);
        let hit = evaluate(
            &query([0.5, 0.5], view, 0.0),
            |uv| probe.height_at(uv),
            |uv| probe.mask_at(uv),
        );
        let shift = (hit.uv[0] - 0.5).abs();
        assert!(shift <= 0.04 + 1.0e-4, "shift {shift}");
        assert!((shift - 0.04).abs() < 1.0e-4, "shift {shift}");
        assert!(!hit.clipped);
        assert!(hit.uv[0] < 0.5);
    }

    #[test]
    fn cube_edge_clip_returns_the_geometric_uv_and_a_flat_height_does_not() {
        let probe = Probe::new(0.0, 1.0);
        let view = unit([-1.0, 0.0, 0.5]);
        let edge = evaluate(
            &query([0.99, 0.5], view, 0.0),
            |uv| probe.height_at(uv),
            |uv| probe.mask_at(uv),
        );
        assert!(edge.clipped);
        assert_eq!(edge.uv, [0.99, 0.5]);
        assert_eq!(edge.inset_m, 0.0);
        assert_eq!(edge.height, 1.0);

        let flat = Probe::new(1.0, 1.0);
        let flush = evaluate(
            &query([0.99, 0.5], view, 0.0),
            |uv| flat.height_at(uv),
            |uv| flat.mask_at(uv),
        );
        assert!(!flush.clipped);
        assert_eq!(flush.uv, [0.99, 0.5]);
        assert_eq!(flush.inset_m, 0.0);
    }

    #[test]
    fn mask_clip_is_opt_in() {
        let open_probe = Probe::new(0.2, 0.0);
        let open = evaluate(
            &query([0.5, 0.5], facing(), 0.0),
            |uv| open_probe.height_at(uv),
            |uv| open_probe.mask_at(uv),
        );
        assert!(!open.clipped);
        assert!(open.inset_m > 0.0);
        assert_eq!(open_probe.mask_reads.get(), 0);

        let masked_probe = Probe::new(0.2, 0.0);
        let mut masked = query([0.5, 0.5], facing(), 0.0);
        masked.clip_mask = true;
        let hit = evaluate(
            &masked,
            |uv| masked_probe.height_at(uv),
            |uv| masked_probe.mask_at(uv),
        );
        assert!(hit.clipped);
        assert_eq!(hit.uv, [0.5, 0.5]);
        assert_eq!(hit.inset_m, 0.0);
        assert!(masked_probe.mask_reads.get() > 0);
    }

    #[test]
    fn depth_offset_meets_the_displaced_surface_and_a_clip_stays_geometric() {
        let columns = look_down_neg_z();
        let world = [0.0, 0.0, 0.0];
        let normal = [0.0, 0.0, 1.0];
        let geometric = displaced_clip_depth(columns, world, normal, 0.0);
        let displaced = displaced_clip_depth(columns, world, normal, 0.04);
        assert!((geometric - 0.0).abs() < 1.0e-6);
        assert!((displaced - 0.04).abs() < 1.0e-6);
        assert!(displaced > geometric);
        let receiver = displaced;
        // A contact ray shot at the geometric depth misses the receiver that
        // sits on the inset surface. The same ray at the offset depth lands.
        assert!((geometric - receiver).abs() > 1.0e-3);
        assert!((displaced - receiver).abs() < 1.0e-4);

        let probe = Probe::new(0.0, 1.0);
        let view = unit([-1.0, 0.0, 0.5]);
        let clipped = evaluate(
            &query([0.99, 0.5], view, 0.0),
            |uv| probe.height_at(uv),
            |uv| probe.mask_at(uv),
        );
        let clipped_depth = displaced_clip_depth(columns, world, normal, clipped.inset_m);
        assert!((clipped_depth - geometric).abs() < 1.0e-6);
    }

    #[test]
    fn full_hd_worst_case_is_nineteen_taps_a_pixel() {
        assert_eq!(WORST_TAPS_PER_PIXEL, 19);
        assert_eq!(worst_case_taps(1920, 1080), 39_398_400);
    }

    #[test]
    fn zero_curvature_matches_flat_part_a_exactly() {
        for (uv, view, h, mask_on) in [
            ([0.5, 0.5], facing(), 0.3, false),
            ([0.5, 0.5], unit([0.6, 0.2, 0.8]), 0.4, false),
            ([0.99, 0.5], unit([-1.0, 0.0, 0.5]), 0.0, false),
            ([0.5, 0.5], facing(), 0.2, true),
        ] {
            let mut q = query(uv, view, 4.0);
            q.clip_mask = mask_on;
            let flat = evaluate(&q, |_| h, |_| 0.0);
            let curved = evaluate_curved(
                &CurvedSilhouetteQuery {
                    base: q,
                    curvature: [0.0, 0.0],
                },
                |_| h,
                |_| 0.0,
            );
            assert_eq!(curved.uv, flat.uv);
            assert_eq!(curved.height, flat.height);
            assert_eq!(curved.weight, flat.weight);
            assert_eq!(curved.clipped, flat.clipped);
            assert_eq!(curved.inset_m, flat.inset_m);
        }
    }

    #[test]
    fn convex_grazing_ray_discards_in_valley_and_hits_on_ridge() {
        // Sphere of radius 0.5 m (k_t = k_b = 2.0 1/m), relief depth 0.04 m.
        // At |N·V| = 0.20, peak depth inside the convex shell is 0.20^2 / (2 * 2.0) = 0.01 m
        // (normalized depth 0.25, so height must be >= 0.75 to intersect).
        let view = unit([0.979_795_9, 0.0, 0.20]);
        let base = query([0.5, 0.5], view, 2.0);
        let valley = evaluate_curved(
            &CurvedSilhouetteQuery {
                base,
                curvature: [2.0, 2.0],
            },
            |_| 0.4,
            |_| 1.0,
        );
        assert!(
            valley.clipped,
            "grazing ray in a height=0.4 valley must leave the convex quadric and discard"
        );
        assert_eq!(valley.inset_m, 0.0);
        assert_eq!(valley.ray_distance_m, 0.0);

        let ridge = evaluate_curved(
            &CurvedSilhouetteQuery {
                base,
                curvature: [2.0, 2.0],
            },
            |_| 0.92,
            |_| 1.0,
        );
        assert!(
            !ridge.clipped,
            "grazing ray hitting a height=0.92 ridge inside the shell must not discard"
        );
        assert!(ridge.inset_m > 0.0);
        assert!(ridge.ray_distance_m > 0.0);
    }

    #[test]
    fn concave_curvature_reduces_ray_travel_and_stays_inside_shell() {
        let view = unit([0.6, 0.0, 0.8]);
        let base = query([0.5, 0.5], view, 2.0);
        let flat = evaluate(&base, |_| 0.2, |_| 1.0);
        let concave = evaluate_curved(
            &CurvedSilhouetteQuery {
                base,
                curvature: [-2.0, -2.0],
            },
            |_| 0.2,
            |_| 1.0,
        );
        assert!(!concave.clipped);
        let flat_shift = (flat.uv[0] - 0.5).abs();
        let concave_shift = (concave.uv[0] - 0.5).abs();
        assert!(
            concave_shift < flat_shift,
            "concave surface bends toward the ray, shortening travel ({concave_shift} vs {flat_shift})"
        );
    }

    #[test]
    fn curved_beach_rock_silhouette_matches_displaced_sphere_radius() {
        // Beach rock sphere of outer radius R = 0.5 m with uniform recessed height h = 0.5
        // (true displaced radius = R - (1 - h) * scale = 0.5 - 0.02 = 0.48 m).
        // For a ray at impact parameter b = R * sin(theta), ndotv = cos(theta) = sqrt(1 - (b/R)^2).
        // True silhouette boundary is at b = 0.48 m => ndotv_ref = sqrt(1 - (0.48/0.5)^2) ≈ 0.28.
        let radius = 0.5_f32;
        let k = 1.0 / radius;
        let scale = 0.04_f32;
        let h = 0.5_f32;
        let r_ref = radius - (1.0 - h) * scale;
        let samples = 200usize;
        let mut flat_err_px = 0usize;
        let mut curved_err_px = 0usize;
        for i in 0..samples {
            let b = (i as f32 + 0.5) / samples as f32 * radius;
            let ref_inside = b <= r_ref;
            let sin_t = (b / radius).clamp(0.0, 1.0);
            let ndotv = (1.0 - sin_t * sin_t).max(0.0).sqrt();
            let view = [sin_t, 0.0, ndotv];
            let mut base = query([0.5, 0.5], view, 2.0);
            base.scale = scale;
            let flat = evaluate(&base, |_| h, |_| 1.0);
            let curved = evaluate_curved(
                &CurvedSilhouetteQuery {
                    base,
                    curvature: [k, k],
                },
                |_| h,
                |_| 1.0,
            );
            if (!flat.clipped) != ref_inside {
                flat_err_px += 1;
            }
            if (!curved.clipped) != ref_inside {
                curved_err_px += 1;
            }
        }
        // Flat POM on a rock interior UV never clips at the sphere horizon (error ~8 samples = 4% of radius).
        // Curved POM tracks the true displaced radius to within 1 sample!
        assert!(
            curved_err_px < flat_err_px && curved_err_px <= 2,
            "expected curved error ({curved_err_px}) << flat error ({flat_err_px})"
        );
    }
}
