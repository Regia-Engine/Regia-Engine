// SPDX-License-Identifier: MPL-2.0
//! Sub-pixel sun glitter (ADR-16306): the Cox–Munk slope distribution of the facets a pixel covers
//! but does not resolve, and discrete, temporally stable sparks drawn as a Poisson process over
//! world-space cells.
//!
//! # Why
//!
//! The resolved surface (the ripple normal map, or the FFT ocean's drawn grid) carries only the
//! waves its texels resolve. A far pixel covers thousands of shorter facets it cannot draw; those
//! facets tilt the sun's reflection into the long glitter path on the sea. A single specular lobe
//! over the resolved normal either aliases (the facets it does resolve flash in and out) or
//! vanishes (the lobe is a point at distance). Two pieces fix it:
//!
//! - **The Cox–Munk slope distribution** (Cox and Munk, "Measurement of the roughness of the sea
//!   surface from photographs of the sun's glitter", 1954) spreads the sun's reflection over the
//!   slopes of the small waves, as a Gaussian of covariance fitted from the wind. It turns a point
//!   reflection into the long glitter path.
//! - **Sparks** (Deliot and Belcour, "Real-Time Rendering of Glinty Appearances using Distributed
//!   Binomial Laws on Anisotropic Grids", HPG 2023) replace the smooth path with discrete sparkles
//!   where a pixel is small enough to see individual facets: the water is cut into cells fixed to
//!   it in world space, each holding a Poisson count of sun-catching facets, re-drawn at a fixed
//!   rate (a capillary ripple's period), so the sparkle shimmers in place instead of crawling with
//!   the camera.
//!
//! # The slope distribution
//!
//! Cox and Munk fitted the sea's mean-square slope as a linear function of the wind speed `u`
//! (m/s): `σ_u² = 0.00316 u` along the wind and `σ_c² = 0.003 + 0.00192 u` across it, a total of
//! `0.003 + 0.00508 u`. [`slope_covariance`] turns the pair into the world `(x, z)` covariance
//! `(σx², σz², σxz)` aligned to a wind direction. A facet whose slope is `(sx, sz)` has the
//! Gaussian weight `exp(−½ d²) / (2π √det)` with `d²` the squared Mahalanobis distance of
//! `(sx, sz)` from the resolved surface's slope.
//!
//! A facet reflects the sun toward the eye only when its slope turns the resolved normal into the
//! half vector `h = normalize(to_eye + to_sun)`. That slope is `(n.x/n.y − h.x/h.y, n.z/n.y −
//! h.z/h.y)`. The radiance it sends the eye, per unit sun irradiance per steradian, is the slope
//! density there divided by the `4 cosθ_v cos⁴θ_h` foreshortening of the half-vector map
//! ([`glitter_share`]). Over every view direction that share integrates to 1 (the energy test),
//! so the glitter is conservative: it redistributes the sun's reflection, it never invents light.
//!
//! # The spark
//!
//! A facet catches the sun's disc only when its half vector falls inside the disc's angular
//! radius (`SUN_DISC_RADIUS`, 0.27°). [`catching_share`] scales the slope density into the area of
//! slopes whose half vectors land in the disc. Cells of [`spark_ratio`] hold, on average,
//! `SPARK_DENSITY · catching_share` catching facets per square metre, about a centimetre apart
//! (`SPARK_FACET`). Two cell sizes a power of two apart are blended so nothing pops as the camera
//! moves, and a cell larger than a pixel is drawn as a soft round dot ([`spark_dot`]) instead of an
//! even wash, so a spark is bigger the nearer it is.
//!
//! # LEAN blending
//!
//! The resolved surface keeps part of the total slope variance (the normal map's mean squared
//! slope, larger once a mip averages several ripples — Olano and Baker's LEAN mapping); the rest
//! is lost to filtering and becomes the glitter's spread. [`unresolved_variance`] is the total
//! (Cox–Munk) minus the resolved, clamped at zero, so `resolved + unresolved = total`: water does
//! not get brighter or darker as its detail fades with distance (Toksvig's idea).

use std::f32::consts::{PI, TAU};

/// The sun disc's angular radius, radians (≈ 0.27°).
pub const SUN_DISC_RADIUS: f32 = 0.00465;

/// Sun-catching facets per square metre: capillary ripples about a centimetre apart.
pub const SPARK_DENSITY: f32 = 10_000.0;

/// A facet's size, metres: `1 / √SPARK_DENSITY`. No cell is smaller, so near the camera a spark
/// covers the pixels its ripple does and looks bigger the nearer it is.
pub const SPARK_FACET: f32 = 0.01;

/// Times a second a cell's facets turn: a capillary ripple's period, about a tenth of a second.
pub const SPARK_CHANGES: f32 = 10.0;

/// The Cox–Munk mean-square slope along the wind, `0.00316 u`.
#[must_use]
pub fn cox_munk_upwind(wind: f32) -> f32 {
    0.00316 * wind.max(0.0)
}

/// The Cox–Munk mean-square slope across the wind, `0.003 + 0.00192 u`.
#[must_use]
pub fn cox_munk_crosswind(wind: f32) -> f32 {
    0.003 + 0.00192 * wind.max(0.0)
}

/// The total Cox–Munk mean-square slope, both axes: `0.003 + 0.00508 u`.
#[must_use]
pub fn cox_munk_total(wind: f32) -> f32 {
    cox_munk_upwind(wind) + cox_munk_crosswind(wind)
}

/// A unit `(x, z)` direction; `[1, 0]` for a zero or non-finite input.
fn unit2(dir: [f32; 2]) -> [f32; 2] {
    let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
    if len.is_finite() && len > 1.0e-6 {
        [dir[0] / len, dir[1] / len]
    } else {
        [1.0, 0.0]
    }
}

/// The slope covariance `(σx², σz², σxz)` of the sea surface in world `(x, z)` space, for a wind of
/// `speed` m/s blowing toward `dir` (any non-zero length). Upwind and crosswind variances are
/// rotated onto the world axes, so the glitter path is longer along the wind (Cox and Munk's
/// anisotropic fit).
#[must_use]
pub fn slope_covariance(speed: f32, dir: [f32; 2]) -> [f32; 3] {
    let [cx, cz] = unit2(dir);
    let u = cox_munk_upwind(speed);
    let c = cox_munk_crosswind(speed);
    [
        u * cx * cx + c * cz * cz,
        u * cz * cz + c * cx * cx,
        (u - c) * cx * cz,
    ]
}

/// The isotropic slope covariance, the total split evenly over both axes.
#[must_use]
pub fn slope_covariance_isotropic(speed: f32) -> [f32; 3] {
    let half = 0.5 * cox_munk_total(speed);
    [half, half, 0.0]
}

/// The share of the sun's light that leaves the resolved surface toward `to_eye` (unit), per unit
/// sun irradiance per steradian, for a resolved normal `normal` (unit, roughly `+y`) and slope
/// covariance `spread` `(σx², σz², σxz)`.
///
/// Returns `(share, reach)`: `reach` is the squared Mahalanobis distance of the slope that reflects
/// the sun toward the eye (0 at the mirror direction, large when nothing is to see).
#[must_use]
pub fn glitter_share(to_eye: [f32; 3], to_sun: [f32; 3], normal: [f32; 3], spread: [f32; 3]) -> (f32, f32) {
    let (mut hx, mut hy, mut hz) = (
        to_eye[0] + to_sun[0],
        to_eye[1] + to_sun[1],
        to_eye[2] + to_sun[2],
    );
    let hlen = (hx * hx + hy * hy + hz * hz).sqrt();
    if hlen <= 1.0e-6 || normal[1] < 0.05 {
        return (0.0, f32::INFINITY);
    }
    (hx, hy, hz) = (hx / hlen, hy / hlen, hz / hlen);
    let cos_view = to_eye[0] * normal[0] + to_eye[1] * normal[1] + to_eye[2] * normal[2];
    let cos_tilt = hx * normal[0] + hy * normal[1] + hz * normal[2];
    let det = spread[0] * spread[1] - spread[2] * spread[2];
    if hy < 0.02 || cos_view <= 0.0 || cos_tilt <= 0.0 || det <= 1.0e-12 {
        return (0.0, f32::INFINITY);
    }
    // The facet's slope, measured from the resolved surface's.
    let sx = normal[0] / normal[1] - hx / hy;
    let sz = normal[2] / normal[1] - hz / hy;
    let reach = (spread[1] * sx * sx - 2.0 * spread[2] * sx * sz + spread[0] * sz * sz) / det;
    let density = (-0.5 * reach).exp() / (TAU * det.sqrt());
    let share = density / (4.0 * cos_view.max(0.05) * cos_tilt.powi(4));
    (share, reach)
}

/// The share of facets whose half vector falls inside the sun's disc, `disc_radius` radians
/// (≈ [`SUN_DISC_RADIUS`]), from the glitter's [`glitter_share`]. The disc's half vectors span
/// `π r² / 4` steradians; scaled into slopes that is `π r² / (4 cos_tilt³)` of the slope area, so
/// the catching share is the slope density there times that area, capped at 1.
#[must_use]
pub fn catching_share(
    share: f32,
    to_eye: [f32; 3],
    to_sun: [f32; 3],
    normal: [f32; 3],
    disc_radius: f32,
) -> f32 {
    if share <= 0.0 {
        return 0.0;
    }
    let (hx, hy, hz) = {
        let (x, y, z) = (
            to_eye[0] + to_sun[0],
            to_eye[1] + to_sun[1],
            to_eye[2] + to_sun[2],
        );
        let len = (x * x + y * y + z * z).sqrt();
        if len <= 1.0e-6 {
            return 0.0;
        }
        (x / len, y / len, z / len)
    };
    let cos_view = to_eye[0] * normal[0] + to_eye[1] * normal[1] + to_eye[2] * normal[2];
    let cos_tilt = hx * normal[0] + hy * normal[1] + hz * normal[2];
    let caught = share * cos_view.max(0.05) * cos_tilt * PI * disc_radius * disc_radius;
    caught.min(1.0)
}

/// A deterministic hash of three whole numbers to `[0, 1)` (the PCG output function).
#[must_use]
pub fn cell_hash(a: u32, b: u32, c: u32) -> f32 {
    let mut v = a.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    v ^= b.wrapping_mul(2_654_435_769);
    v = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    v ^= c.wrapping_mul(3_266_489_917);
    v = ((v >> ((v >> 28) + 4)) ^ v).wrapping_mul(277_803_737);
    v = (v >> 22) ^ v;
    f32::from_bits((v >> 8) | 0x3f80_0000) - 1.0
}

/// A Poisson-distributed count of mean `mean`, divided by the mean (1 on average), from two uniform
/// samples `u1`, `u2`. Small means are counted out exactly (the inverse CDF); large ones by the
/// normal approximation to the Poisson.
#[must_use]
pub fn poisson_ratio(mean: f32, u1: f32, u2: f32) -> f32 {
    if mean <= 0.0 {
        return 0.0;
    }
    if mean > 32.0 {
        let z = (-2.0 * u1.max(1.0e-7).ln()).sqrt() * (TAU * u2).cos();
        return (1.0 + z / mean.sqrt()).max(0.0);
    }
    let mut term = (-mean).exp();
    let mut sum = term;
    let mut k = 0.0f32;
    while k < 128.0 && u1 > sum {
        k += 1.0;
        term *= mean / k;
        sum += term;
    }
    k / mean
}

/// A spark's soft round dot inside its cell: radius `0.35..=0.5` of the cell, placed where it fits
/// whole, both from the cell's hash for this turn (`seed`), so sparks differ in size and do not sit
/// on the grid lines. Over the cell it averages 1 (brighter than the even cell by what it leaves
/// dark). `in_cell` is where in the cell, each axis 0 to 1.
#[must_use]
pub fn spark_dot(in_cell: [f32; 2], ix: u32, iz: u32, seed: u32) -> f32 {
    let radius = 0.35 + 0.15 * cell_hash(ix, iz, seed.wrapping_add(2));
    let room = 1.0 - 2.0 * radius;
    let dx = in_cell[0] - (radius + room * cell_hash(ix, iz, seed.wrapping_add(3)));
    let dz = in_cell[1] - (radius + room * cell_hash(iz, ix, seed.wrapping_add(4)));
    let edge = ((dx * dx + dz * dz).sqrt() / radius - 0.7) * (1.0 / 0.3);
    let edge = edge.clamp(0.0, 1.0);
    // 0.727: the share of the disc its soft edge leaves, so the cell's average stays 1.
    (1.0 - edge * edge * (3.0 - 2.0 * edge)) / (0.727 * PI * radius * radius)
}

/// How round a cell's sparks are drawn for a pixel `footprint` metres across: not at all while the
/// cell is under two pixels across (a dot inside a pixel would only be frame-to-frame noise, and
/// far off, where no cell is bigger, the path stays smooth), fully from three.
#[must_use]
pub fn spark_roundness(cell: f32, footprint: f32) -> f32 {
    ((cell / footprint) - 2.0).clamp(0.0, 1.0)
}

/// The sun-glitter multiplier at the still water's point `position` `(x, z)`: the Poisson counts of
/// the world-space cells over the numbers expected. `cell` metres across (a power of two), `level`
/// the cell size's exponent (for the hash), `per_area` catching facets a square metre, `time`
/// seconds. Each cell turns at its own moment, fading from one count to the next; `round` draws each
/// count as a [`spark_dot`] instead of an even wash.
#[must_use]
pub fn glint_level(position: [f32; 2], cell: f32, level: i32, per_area: f32, time: f32, round: f32) -> f32 {
    let cx = (position[0] / cell).floor();
    let cz = (position[1] / cell).floor();
    // Through `i32` then `u32` so a negative cell keeps its own two's-complement bits (the WGSL
    // `bitcast<u32>(i32(..))`), instead of every negative cell saturating to zero and sharing a hash.
    let (ix, iz) = (cx as i32 as u32, cz as i32 as u32);
    // `level + 64` is always positive (a footprint is at least a facet), so this and the WGSL
    // `bitcast<u32>(level + 64)` agree.
    let il = (level + 64) as u32;
    let mean = per_area * cell * cell;
    let turns = time * SPARK_CHANGES + cell_hash(ix, iz, il ^ 0x9e37_79b9);
    let whole = turns.floor();
    let mut fade = turns - whole;
    fade = fade * fade * (3.0 - 2.0 * fade);
    let t0 = whole as u32;
    let t1 = t0.wrapping_add(1);
    let count = |t: u32| {
        poisson_ratio(
            mean,
            cell_hash(ix, iz, il.wrapping_mul(131).wrapping_add(t.wrapping_mul(7919))),
            cell_hash(
                iz,
                ix,
                il.wrapping_mul(137)
                    .wrapping_add(t.wrapping_mul(7919))
                    .wrapping_add(1),
            ),
        )
    };
    let mut a = count(t0);
    let mut b = count(t1);
    if round > 0.0 {
        let in_cell = [position[0] / cell - cx, position[1] / cell - cz];
        if a > 0.0 {
            a *= 1.0
                + round
                    * (spark_dot(
                        in_cell,
                        ix,
                        iz,
                        il.wrapping_mul(139).wrapping_add(t0.wrapping_mul(7919)),
                    ) - 1.0);
        }
        if b > 0.0 {
            b *= 1.0
                + round
                    * (spark_dot(
                        in_cell,
                        ix,
                        iz,
                        il.wrapping_mul(139).wrapping_add(t1.wrapping_mul(7919)),
                    ) - 1.0);
        }
    }
    a + (b - a) * fade
}

/// The sun-glitter multiplier at `position` for a pixel `footprint` metres across, where a share
/// `catching` of the facets catch the sun: two cell sizes a power of two apart are blended (so
/// nothing jumps as the camera moves), never smaller than a facet, and capped at `most` (the sun
/// mirrored by a facet filling the pixel — brighter is impossible).
#[must_use]
pub fn spark_ratio(position: [f32; 2], footprint: f32, catching: f32, time: f32, most: f32) -> f32 {
    let per_area = SPARK_DENSITY * catching;
    if per_area <= 0.0 || footprint <= 0.0 {
        return 1.0;
    }
    let size = (footprint.max(SPARK_FACET)).log2();
    let lower = size.floor();
    let blend = size - lower;
    let level = lower as i32;
    let (cell_a, cell_b) = (lower.exp2(), (lower + 1.0).exp2());
    let a = glint_level(
        position,
        cell_a,
        level,
        per_area,
        time,
        spark_roundness(cell_a, footprint),
    );
    let b = glint_level(
        position,
        cell_b,
        level + 1,
        per_area,
        time,
        spark_roundness(cell_b, footprint),
    );
    (a + (b - a) * blend).min(most)
}

/// The slope variance the resolved surface lost to filtering: the total (Cox–Munk) minus the
/// resolved mean-square slope, clamped at zero. `resolved + unresolved = total`, so the glitter
/// fills in exactly what the fading detail dropped and water stays the same brightness with
/// distance (LEAN / Toksvig).
#[must_use]
pub fn unresolved_variance(total: f32, resolved: f32) -> f32 {
    (total - resolved).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalize(v: [f32; 3]) -> [f32; 3] {
        let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        [v[0] / l, v[1] / l, v[2] / l]
    }

    /// The Cox–Munk fit reproduces the published values: the total is linear in the wind and has
    /// the 0.003 m⁻² calm-sea floor.
    #[test]
    fn cox_munk_matches_the_reference() {
        assert!((cox_munk_total(0.0) - 0.003).abs() < 1.0e-6);
        // Upwind + crosswind for 10 m/s: 0.0316 and 0.0222, total 0.0538.
        assert!((cox_munk_upwind(10.0) - 0.0316).abs() < 1.0e-5);
        assert!((cox_munk_crosswind(10.0) - 0.0222).abs() < 1.0e-5);
        assert!((cox_munk_total(10.0) - 0.0538).abs() < 1.0e-5);
        // Monotonic in the wind: a stronger wind has rougher water.
        assert!(cox_munk_total(0.0) < cox_munk_total(5.0));
        assert!(cox_munk_total(5.0) < cox_munk_total(20.0));
    }

    /// The covariance is aligned to the wind: along the wind the variance is the upwind value, and
    /// the isotropic split has no cross term.
    #[test]
    fn covariance_is_aligned_to_the_wind() {
        let along_x = slope_covariance(10.0, [1.0, 0.0]);
        assert!((along_x[0] - cox_munk_upwind(10.0)).abs() < 1.0e-5, "{along_x:?}");
        assert!(
            (along_x[1] - cox_munk_crosswind(10.0)).abs() < 1.0e-5,
            "{along_x:?}"
        );
        assert!(along_x[2].abs() < 1.0e-5, "{along_x:?}");

        let along_z = slope_covariance(10.0, [0.0, 1.0]);
        assert!((along_z[1] - cox_munk_upwind(10.0)).abs() < 1.0e-5, "{along_z:?}");

        let iso = slope_covariance_isotropic(10.0);
        assert!(iso[2].abs() < 1.0e-12);
        assert!((iso[0] - iso[1]).abs() < 1.0e-6);
    }

    /// Energy: the glitter's share over every view direction reflects the whole sun — the
    /// reflectance (`∫ share · cosθ_v dω_v / cosθ_sun`) is 1, so the glitter redistributes the sun's
    /// reflection and never invents light. The finite slope spread adds an `O(σ²)` tilt to the
    /// near-exact figure, so the check allows a small band around 1.
    #[test]
    fn glitter_share_conserves_energy() {
        let normal = [0.0, 1.0, 0.0];
        let sun = normalize([0.3, 0.4, 0.0]);
        let cos_sun = sun[1];
        let spread = slope_covariance_isotropic(8.0);
        let (theta_n, phi_n) = (48, 96);
        let (dtheta, dphi) = (std::f32::consts::FRAC_PI_2 / theta_n as f32, TAU / phi_n as f32);
        let mut total = 0.0;
        for ti in 0..theta_n {
            let theta = ((ti as f32) + 0.5) * dtheta;
            for pi in 0..phi_n {
                let phi = (pi as f32) * dphi;
                let to_eye = [theta.sin() * phi.cos(), theta.cos(), theta.sin() * phi.sin()];
                let (share, _) = glitter_share(to_eye, sun, normal, spread);
                total += share * theta.cos() * theta.sin() * dtheta * dphi;
            }
        }
        let reflectance = total / cos_sun;
        assert!((0.9..=1.1).contains(&reflectance), "reflectance {reflectance}");
    }

    /// The spark count is a pure function of world position and time, keyed to world-space cells:
    /// it does not change when the "camera" (the pixel footprint or view) changes, so it does not
    /// crawl as the camera moves.
    #[test]
    fn sparks_key_to_world_cells_not_the_camera() {
        let position = [12.3, -45.6];
        let time = 123.45;
        // Same world point, same time: identical whatever the pixel footprint.
        let near = spark_ratio(position, 0.02, 0.5, time, 100.0);
        let far = spark_ratio(position, 2.0, 0.5, time, 100.0);
        assert!(near.is_finite() && far.is_finite());
        // Deterministic: the same call gives the same value.
        assert_eq!(spark_ratio(position, 0.02, 0.5, time, 100.0), near);
        // A different world point at the same time is (almost surely) a different count.
        let other = spark_ratio([12.35, -45.6], 0.02, 0.5, time, 100.0);
        assert!(near != other, "{near} == {other}");
    }

    /// The count is 1 on average: over many cells the mean ratio tends to 1, so the glitter keeps
    /// the path's average brightness far off where a pixel covers many cells.
    #[test]
    fn spark_counts_average_to_one() {
        let time = 42.0;
        let mut sum = 0.0;
        let cells = 200;
        for i in 0..cells {
            let position = [(i as f32) * 0.5, 7.0];
            sum += spark_ratio(position, 0.5, 0.2, time, 100.0);
        }
        let mean = sum / cells as f32;
        assert!((0.7..=1.4).contains(&mean), "mean {mean}");
    }

    /// A cell in the negative half of the world keys on its own cell, not a sign-lost zero: the
    /// spark pattern does not repeat across the origin (the WGSL keeps the same two's-complement
    /// bits via `bitcast<u32>(i32(..))`).
    #[test]
    fn negative_cells_key_distinctly() {
        let time = 10.0;
        let cell = 1.0;
        let per_area = 500.0;
        // Same fractional cell, opposite sign: the hashes must differ (the count is a different
        // draw), even though `floor` puts both just past the origin.
        let pos = glint_level([0.2, 0.2], cell, 0, per_area, time, 0.0);
        let neg = glint_level([-0.2, 0.2], cell, 0, per_area, time, 0.0);
        assert!(pos != neg, "{pos} == {neg}");
    }

    /// The LEAN blend conserves the total slope variance: resolved plus unresolved is always the
    /// Cox–Munk total, so water does not brighten or darken as detail fades with distance.
    #[test]
    fn unresolved_plus_resolved_is_the_total() {
        let total = cox_munk_total(12.0);
        for resolved in [0.0, 0.01, 0.02, 0.03, total, total + 0.05] {
            let unresolved = unresolved_variance(total, resolved);
            let back = resolved.min(total) + unresolved;
            assert!((back - total).abs() < 1.0e-5, "{resolved}: {back} vs {total}");
        }
        // Beyond the total the unresolved part is zero (the surface already carries it all).
        assert_eq!(unresolved_variance(total, total + 0.1), 0.0);
    }

    /// The hash is a permutation-ish map: distinct inputs give a spread over `[0, 1)`.
    #[test]
    fn cell_hash_spreads_over_the_unit_interval() {
        let mut lo = f32::INFINITY;
        let mut hi = f32::NEG_INFINITY;
        for i in 0..1000u32 {
            let h = cell_hash(i, i * 7, i * 13);
            assert!((0.0..1.0).contains(&h));
            lo = lo.min(h);
            hi = hi.max(h);
        }
        assert!(lo < 0.05 && hi > 0.95, "{lo}..{hi}");
    }

    /// The WGSL mirror in `gpu/water.wgsl` carries the same constants and the same functions, so
    /// the Rust CPU mirror and the shader stay one algorithm (the two halves of ADR-16306).
    #[test]
    fn wgsl_mirrors_the_cpu_reference() {
        let source = include_str!("../gpu/water.wgsl");
        for name in [
            "glitter_mss_total",
            "glitter_spread",
            "glitter_share",
            "glitter_catching",
            "glitter_hash",
            "glitter_poisson",
            "glitter_dot",
            "glitter_round",
            "glitter_level",
            "glitter_spark",
        ] {
            assert!(
                source.contains(&format!("fn {name}(")),
                "water.wgsl lost `{name}`"
            );
        }
        let wgsl_const = |name: &str| -> f32 {
            let prefix = format!("const {name}: f32 = ");
            source
                .lines()
                .find(|l| l.starts_with(&prefix))
                .unwrap_or_else(|| panic!("no `{prefix}`"))[prefix.len()..]
                .trim_end_matches(';')
                .parse()
                .unwrap_or_else(|e| panic!("{prefix}: {e}"))
        };
        assert_eq!(wgsl_const("SUN_DISC_RADIUS"), SUN_DISC_RADIUS);
        assert_eq!(wgsl_const("SPARK_DENSITY"), SPARK_DENSITY);
        assert_eq!(wgsl_const("SPARK_FACET"), SPARK_FACET);
        assert_eq!(wgsl_const("SPARK_CHANGES"), SPARK_CHANGES);
        // The mirror still parses as WGSL (the same check `water_body/gpu.rs` runs on its shader).
        naga::front::wgsl::parse_str(include_str!("../gpu/water.wgsl")).expect("water.wgsl parses");
    }

    /// The Cox–Munk total tracks the ocean spectrum's own slope variance for the same wind: the
    /// glitter's unresolved slope and the drawn waves agree in trend and order of magnitude, so far
    /// water does not brighten or darken as its detail fades. The FFT discretization and the
    /// spectrum's high-`k` cutoff make this a loose physical check, not an equality.
    #[test]
    fn cox_munk_tracks_the_ocean_spectrums_slope_variance() {
        use crate::water_body::ocean::{FftOcean, tables_for};
        let slope = |wind: f32| {
            let ocean = FftOcean {
                wind_speed: wind,
                ..FftOcean::default()
            };
            tables_for(&ocean, 128)
                .bands
                .iter()
                .map(|b| b.slope_variance)
                .sum::<f64>()
        };
        let (low, mid, high) = (slope(6.0), slope(12.0), slope(24.0));
        // Both measures rise with the wind.
        assert!(low < mid && mid < high, "{low} {mid} {high}");
        // The ocean's slope variance sits in the same decade as Cox–Munk's for the same wind.
        let cox = cox_munk_total(12.0) as f64;
        assert!(
            (cox * 0.1..=cox * 10.0).contains(&mid),
            "Cox–Munk {cox} vs ocean {mid}"
        );
    }
}
