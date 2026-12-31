// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/zicore/swash, commit 339d120),
// Copyright (c) 2026 Zicore, MIT licence.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.

//! Crest-foam lace and rafts (ADR-16498).
//!
//! The drawn foam amount stays the Jacobian coverage from `ocean_foam`. This module only breaks
//! that coverage into a look: a lace of holes whose rank is an area share, and raft bubbles whose
//! caps stand 0.62 radii above the contact circle. It is off unless
//! [`FftOcean::foam_look`](super::ocean::FftOcean::foam_look) is set. The fragment shader's
//! `foam_look_cover` is [`foam_cover`].
//!
//! Two fields:
//!
//! * [`pack_discs`] / [`raster_lace`] / [`cdf_ranks`] are the bake. Discs relax and separate on a
//!   torus, the lace is the smooth distance to those holes, and a threshold on the rank keeps
//!   that share of the texels.
//! * [`foam_cover`] is what a pixel evaluates. The same bowl, on a 3×3 window, is ranked through
//!   [`LACE_KNOTS`] (the measured CDF of that field) and passed through the same thickness,
//!   scatter, alive and cap functions as the bake's shading.

use super::ocean_filter::ocean_hash;

/// Lace tile, metres. Whole-number frequencies of this tile stay periodic.
pub const LACE_TILE: f32 = 6.4;
/// Raft tile, metres.
pub const RAFT_TILE: f32 = 0.78;
/// Disc cells on a side of the bake.
pub const DISC_GRID: u32 = 16;
/// Relax passes before the separating shrink.
const RELAX_STEPS: u32 = 8;
const R_MIN: f32 = 0.28;
const R_MAX: f32 = 0.62;
const BOWL_SHARP: f32 = 2.4;

/// Quantiles of [`procedural_raw`] over a 16×16 block of lace cells (eight samples on a side),
/// shares `0, 1/8, …, 1`.
///
/// One cell is one bowl, so a single cell is not the sea's area share. [`foam_lace_rank`]
/// interpolates these knots, and the shader's `LACE_K0` … `LACE_K8` are the same numbers.
pub const LACE_KNOTS: [f32; 9] = [
    -0.796099, -0.470512, -0.412724, -0.366160, -0.325794, -0.284539, -0.232313, -0.158564, 0.233600,
];

/// One packed disc. Coordinates are in grid cells on the torus `[0, DISC_GRID)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoamDisc {
    /// Centre x, in cells.
    pub x: f32,
    /// Centre z, in cells.
    pub z: f32,
    /// Radius in cells. `0` is an empty cell.
    pub radius: f32,
}

/// Thickness moments of a foam density. `T = mean − spread * G` with `G` about N(0, 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoamProfile {
    /// Mean thickness.
    pub mean: f32,
    /// How far the lace swings the thickness. `0` is a flat sheet.
    pub spread: f32,
}

/// `mean = 1.25 a − 0.12 + 0.3 ln(d / (d + 0.15))`, `spread = 0.28 + 0.32 a lacing`,
/// with `d = max(density, 1e-4)`, `k = 1 / (1 + 0.22 d)`, `a = d k`.
#[must_use]
pub fn foam_profile(density: f32, lacing: f32) -> FoamProfile {
    let d = density.max(1.0e-4);
    let k = 1.0 / (1.0 + 0.22 * d);
    let amount = d * k;
    FoamProfile {
        mean: 1.25 * amount - 0.12 + 0.3 * (d / (d + 0.15)).ln(),
        spread: 0.28 + 0.32 * amount * lacing,
    }
}

/// Two-flux scatter of thickness `t`: `τ = 3.2 max(t − 0.25, 0)`, then `min(1, 1.2 τ / (1 + τ))`.
#[must_use]
pub fn foam_scatter(thickness: f32) -> f32 {
    let tau = 3.2 * (thickness - 0.25).max(0.0);
    (1.2 * tau / (1.0 + tau)).min(1.0)
}

/// Share of raft bubbles still visible at thickness `t`. `patch` is in `0..1`.
#[must_use]
pub fn foam_alive(thickness: f32, patch: f32) -> f32 {
    smoothstep(0.0, 0.5, thickness) * lerp(1.0, lerp(0.45, 1.0, patch), smoothstep(0.55, 1.15, thickness))
}

/// Spherical cap over the unit circle, 0.62 radii tall: 1 in the middle, 0 at the rim.
#[must_use]
pub fn foam_cap(rho: f32) -> f32 {
    ((1.2455 - rho * rho).max(0.0).sqrt() - 0.496).max(0.0) / 0.62
}

/// Fine-foam cover: `smoothstep(0.25, 0.95, t)`.
#[must_use]
pub fn foam_fine(thickness: f32) -> f32 {
    smoothstep(0.25, 0.95, thickness)
}

/// Hastings-style probit. `u` is clamped to `[0.0005, 0.9995]` before the fit.
#[must_use]
pub fn foam_probit(unit: f32) -> f32 {
    let p = unit.clamp(0.0005, 0.9995);
    let q = p.min(1.0 - p);
    let t = (-2.0 * q.ln()).sqrt();
    let z = t
        - (2.515_517 + 0.802_853 * t + 0.010_328 * t * t)
            / (1.0 + 1.432_788 * t + 0.189_269 * t * t + 0.001_308 * t * t * t);
    if p < 0.5 { -z } else { z }
}

/// Slow bend so a lace tile does not line up with itself. Coefficients match the shader.
#[must_use]
pub fn foam_warp(x: f32, z: f32) -> [f32; 2] {
    let a = [(z * 0.83 + 1.3).sin(), (x * 0.71 + 4.1).sin()];
    let b = [
        (z * 0.37 + a[0] * 0.8 + 2.7).sin(),
        (x * 0.43 + a[1] * 0.8 + 0.4).sin(),
    ];
    [a[0] * 0.13 + b[0] * 0.34, a[1] * 0.15 + b[1] * 0.31]
}

/// Rank in `0..1` of one raw lace sample through [`LACE_KNOTS`].
#[must_use]
pub fn foam_lace_rank(raw: f32) -> f32 {
    let k = &LACE_KNOTS;
    if raw <= k[0] {
        return 0.0;
    }
    if raw >= k[8] {
        return 1.0;
    }
    for i in 0..8 {
        if raw <= k[i + 1] {
            let span = (k[i + 1] - k[i]).max(1.0e-8);
            let t = (raw - k[i]) / span;
            return (i as f32 + t) / 8.0;
        }
    }
    1.0
}

/// Lace value about N(0, 1): the probit of [`foam_lace_rank`] of the 3×3 bowl field.
#[must_use]
pub fn foam_lace_g(x: f32, z: f32) -> f32 {
    foam_probit(foam_lace_rank(procedural_raw(x, z)))
}

/// Visible foam in `0..1` at world `(x, z)` for a crest density in `0..2`.
///
/// `0` when the density is `0` or the local thickness is ≤ 0 (a hole). Thick lace is white
/// through [`foam_scatter`]; a raft dome ([`foam_cap`]) stands in where [`foam_alive`] is on.
#[must_use]
pub fn foam_cover(density: f32, x: f32, z: f32) -> f32 {
    let d = density.clamp(0.0, 2.0);
    if d <= 0.0 {
        return 0.0;
    }
    let g = foam_lace_g(x, z);
    let profile = foam_profile(d, 1.0);
    let t = profile.mean - profile.spread * g;
    if t <= 0.0 {
        return 0.0;
    }
    let patch = ocean_hash(floor_i32(x * 0.17), floor_i32(z * 0.17))[0];
    let alive = foam_alive(t, patch);
    let raft = alive * foam_cap(raft_rho(x, z).min(1.0));
    let white = foam_scatter(t) * foam_fine(t);
    (white * (1.0 - 0.35 * raft) + raft * foam_scatter(t)).clamp(0.0, 1.0)
}

/// The 3×3 bowl field the shader ranks. Low inside a hole, high on the ridge between holes.
#[must_use]
pub fn procedural_raw(x: f32, z: f32) -> f32 {
    let w = foam_warp(x, z);
    let p = [(x + w[0]) / LACE_TILE, (z + w[1]) / LACE_TILE];
    let cell = [floor_i32(p[0]), floor_i32(p[1])];
    let mut acc = 0.0f32;
    for dz in -1..=1 {
        for dx in -1..=1 {
            acc += bowl(p, [cell[0].wrapping_add(dx), cell[1].wrapping_add(dz)]);
        }
    }
    -acc.max(1.0e-12).ln() / BOWL_SHARP
}

/// Quantiles of [`procedural_raw`] on the 16×16-cell grid [`LACE_KNOTS`] was measured on.
///
/// Each cell is `LACE_TILE` metres and is sampled on an 8×8 lattice at half-texel centres.
#[must_use]
pub fn measure_lace_knots() -> [f32; 9] {
    const TILES: u32 = 16;
    const N: u32 = 8;
    let mut values = Vec::with_capacity((TILES * TILES * N * N) as usize);
    for tile_z in 0..TILES {
        for tile_x in 0..TILES {
            for j in 0..N {
                for i in 0..N {
                    let x = (tile_x as f32 + (i as f32 + 0.5) / N as f32) * LACE_TILE;
                    let z = (tile_z as f32 + (j as f32 + 0.5) / N as f32) * LACE_TILE;
                    values.push(procedural_raw(x, z));
                }
            }
        }
    }
    values.sort_by(f32::total_cmp);
    let last = values.len() - 1;
    let mut knots = [0.0; 9];
    for (k, knot) in knots.iter_mut().enumerate() {
        let t = k as f32 / 8.0;
        let idx = ((t * last as f32).round() as usize).min(last);
        *knot = values[idx];
    }
    knots
}

/// Seed, relax and separate discs on the `DISC_GRID` torus.
///
/// A cell starts jittered inside itself. Eight relax passes push overlaps apart and pull near
/// misses together, then each disc shrinks so it no longer crosses a larger neighbour. An empty
/// cell has radius 0.
#[must_use]
pub fn pack_discs() -> Vec<FoamDisc> {
    let n = DISC_GRID;
    let mut buf = seed_discs(n);
    for _ in 0..RELAX_STEPS {
        buf = relax_once(&buf, n);
    }
    buf = separate_once(&buf, n);
    buf.into_iter()
        .map(|d| FoamDisc {
            x: d[0],
            z: d[1],
            radius: d[2],
        })
        .collect()
}

/// Soft-bowl lace of `discs` on an `n`×`n` torus. The value is `0.5 − 0.22 v`, with `v` the
/// smoothed distance to the holes (high on the threads that survive, low inside a hole).
#[must_use]
pub fn raster_lace(discs: &[FoamDisc], n: u32) -> Vec<f32> {
    let n = n.max(1);
    let g = DISC_GRID as f32;
    let mut out = Vec::with_capacity((n * n) as usize);
    for j in 0..n {
        for i in 0..n {
            let uv = [(i as f32 + 0.5) / n as f32, (j as f32 + 0.5) / n as f32];
            out.push(0.5 - 0.22 * lace_at(discs, uv, g));
        }
    }
    out
}

/// Mid-rank of each sample: the share strictly smaller, plus half the share that ties, over `0..1`.
#[must_use]
pub fn cdf_ranks(values: &[f32]) -> Vec<f32> {
    let n = values.len();
    if n == 0 {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| values[a].total_cmp(&values[b]));
    let mut ranks = vec![0.0; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && values[order[j]].total_cmp(&values[order[i]]).is_eq() {
            j += 1;
        }
        let rank = (i as f32 + 0.5 * (j - i) as f32) / n as f32;
        for slot in order.iter().take(j).skip(i) {
            ranks[*slot] = rank;
        }
        i = j;
    }
    ranks
}

fn bowl(p: [f32; 2], cell: [i32; 2]) -> f32 {
    let h = ocean_hash(cell[0], cell[1]);
    let h2 = ocean_hash(cell[0].wrapping_add(19), cell[1].wrapping_add(7));
    let j = [(h[0] - 0.5) * 0.8, (h[1] - 0.5) * 0.8];
    let r = 0.28 + 0.34 * h2[0];
    let d0 = p[0] - (cell[0] as f32 + 0.5 + j[0]);
    let d1 = p[1] - (cell[1] as f32 + 0.5 + j[1]);
    let s0 = (d0.hypot(d1) - r) / (0.55 + 0.45 * r);
    let shaped = if s0 < 0.0 { s0 * (0.22 + 0.78 * h2[1]) } else { s0 };
    (-shaped * BOWL_SHARP).exp()
}

fn raft_rho(x: f32, z: f32) -> f32 {
    let p = [x / RAFT_TILE, z / RAFT_TILE];
    let cell = [floor_i32(p[0]), floor_i32(p[1])];
    let h = ocean_hash(cell[0].wrapping_add(5209), cell[1].wrapping_add(3));
    let h2 = ocean_hash(cell[0].wrapping_add(8), cell[1].wrapping_add(8));
    let cx = cell[0] as f32 + 0.5 + (h[0] - 0.5) * 0.9;
    let cz = cell[1] as f32 + 0.5 + (h[1] - 0.5) * 0.9;
    let r = 0.35 + 0.25 * h2[0];
    let d0 = p[0] - cx;
    let d1 = p[1] - cz;
    d0.hypot(d1) / r.max(1.0e-3)
}

/// Disc buffer entry: xy centre in cells, radius, luck in `0..1`.
fn seed_discs(n: u32) -> Vec<[f32; 4]> {
    let mut out = Vec::with_capacity((n * n) as usize);
    for z in 0..n {
        for x in 0..n {
            let a = rand3(x, z, 11);
            let b = rand3(x, z, 23);
            let cl = 0.5
                + 0.5
                    * foam_noise(
                        [
                            (x as f32 + 0.5) * 3.0 / n as f32,
                            (z as f32 + 0.5) * 3.0 / n as f32,
                        ],
                        3,
                        5,
                    );
            let keep = 0.72 * lerp(1.0, 2.0 * cl * cl * 1.6, 0.55);
            let alive = b[0] < keep;
            let radius = if alive {
                R_MIN + (R_MAX - R_MIN) * a[2].powf(1.4)
            } else {
                0.0
            };
            let jx = (a[0] - 0.5) * 0.95;
            let jz = (a[1] - 0.5) * 0.95;
            out.push([x as f32 + 0.5 + jx, z as f32 + 0.5 + jz, radius, b[1]]);
        }
    }
    out
}

fn relax_once(src: &[[f32; 4]], n: u32) -> Vec<[f32; 4]> {
    let g = n as i32;
    let mut out = Vec::with_capacity(src.len());
    for z in 0..g {
        for x in 0..g {
            let i = (z as u32 * n + x as u32) as usize;
            let me = src[i];
            if me[2] <= 0.0 {
                out.push(me);
                continue;
            }
            let mut push = [0.0f32, 0.0];
            for dz in -3..=3 {
                for dx in -3..=3 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let c = [x + dx, z + dz];
                    let (oi, shift) = wrapped(c, g);
                    let o = src[oi];
                    if o[2] <= 0.0 {
                        continue;
                    }
                    let d = [me[0] - (o[0] + shift[0]), me[1] - (o[1] + shift[1])];
                    let len = d[0].hypot(d[1]).max(1.0e-4);
                    let touch = (me[2] + o[2]) * 1.02;
                    let share = (o[2] * o[2]) / (me[2] * me[2] + o[2] * o[2]);
                    if len < touch {
                        let s = (touch - len) * share / len;
                        push[0] += d[0] * s;
                        push[1] += d[1] * s;
                    } else if len < touch + 0.35 {
                        let s = 0.12 * (len - touch).min(0.15) * share / len;
                        push[0] -= d[0] * s;
                        push[1] -= d[1] * s;
                    }
                }
            }
            let home = [x as f32 + 0.5, z as f32 + 0.5];
            let px = me[0] + (push[0] * 0.55).clamp(-0.25, 0.25);
            let pz = me[1] + (push[1] * 0.55).clamp(-0.25, 0.25);
            out.push([
                home[0] + (px - home[0]).clamp(-0.42, 0.42),
                home[1] + (pz - home[1]).clamp(-0.42, 0.42),
                me[2],
                me[3],
            ]);
        }
    }
    out
}

fn separate_once(src: &[[f32; 4]], n: u32) -> Vec<[f32; 4]> {
    let g = n as i32;
    let mut out = Vec::with_capacity(src.len());
    for z in 0..g {
        for x in 0..g {
            let i = (z as u32 * n + x as u32) as usize;
            let mut me = src[i];
            if me[2] > 0.0 {
                for dz in -3..=3 {
                    for dx in -3..=3 {
                        let c = [x + dx, z + dz];
                        let (oi, shift) = wrapped(c, g);
                        let o = src[oi];
                        if o[2] <= 0.0 || oi == i {
                            continue;
                        }
                        let smaller = o[2] < src[i][2];
                        let same = o[2].total_cmp(&src[i][2]).is_eq();
                        if smaller || (same && oi < i) {
                            continue;
                        }
                        let d0 = me[0] - o[0] - shift[0];
                        let d1 = me[1] - o[1] - shift[1];
                        me[2] = me[2].min(d0.hypot(d1) * 0.985 - o[2]);
                    }
                }
                if me[2] < R_MIN * 0.7 {
                    me[2] = 0.0;
                }
            }
            out.push(me);
        }
    }
    out
}

fn wrapped(c: [i32; 2], g: i32) -> (usize, [f32; 2]) {
    let wx = c[0].rem_euclid(g);
    let wz = c[1].rem_euclid(g);
    let shift = [
        (c[0] as f32 / g as f32).floor() * g as f32,
        (c[1] as f32 / g as f32).floor() * g as f32,
    ];
    ((wz as u32 * g as u32 + wx as u32) as usize, shift)
}

fn lace_at(discs: &[FoamDisc], uv: [f32; 2], g: f32) -> f32 {
    let f0 = (g * 0.42).round().max(1.0) as u32;
    let f1 = (g * 0.95).round().max(1.0) as u32;
    let f2 = (g * 2.3).round().max(1.0) as u32;
    let mut p = [uv[0] * g, uv[1] * g];
    p[0] += foam_noise([uv[0] * f0 as f32, uv[1] * f0 as f32], f0, 41) * 0.46;
    p[1] += foam_noise([uv[0] * f0 as f32, uv[1] * f0 as f32], f0, 43) * 0.46;
    p[0] += foam_noise([uv[0] * f1 as f32, uv[1] * f1 as f32], f1, 47) * 0.24;
    p[1] += foam_noise([uv[0] * f1 as f32, uv[1] * f1 as f32], f1, 53) * 0.24;
    p[0] += foam_noise([uv[0] * f2 as f32, uv[1] * f2 as f32], f2, 59) * 0.07;
    p[1] += foam_noise([uv[0] * f2 as f32, uv[1] * f2 as f32], f2, 61) * 0.07;
    let cell = [floor_i32(p[0]), floor_i32(p[1])];
    let mut acc = 0.0f32;
    for dz in -3..=3 {
        for dx in -3..=3 {
            let c = [cell[0] + dx, cell[1] + dz];
            let (idx, shift) = wrapped(c, DISC_GRID as i32);
            let Some(disc) = discs.get(idx) else {
                continue;
            };
            if disc.radius <= 0.0 {
                continue;
            }
            let shape = rand3(idx as u32, 97, 83);
            let mut d = [p[0] - disc.x - shift[0], p[1] - disc.z - shift[1]];
            let ang = shape[0] * std::f32::consts::PI;
            let e = [ang.cos(), ang.sin()];
            let along = d[0] * e[0] + d[1] * e[1];
            let stretch = 1.0 / (1.0 + 0.6 * shape[1]) - 1.0;
            d[0] += e[0] * along * stretch;
            d[1] += e[1] * along * stretch;
            let s = (d[0].hypot(d[1]) - disc.radius) / (0.55 + 0.45 * disc.radius);
            let shaped = if s < 0.0 {
                s * lerp(0.22, 1.0, smoothstep(0.30, 0.62, shape[2]))
            } else {
                s
            };
            acc += (-shaped * BOWL_SHARP).exp();
        }
    }
    let mut v = -acc.max(1.0e-12).ln() / BOWL_SHARP;
    let s0 = (g * 0.16).round().max(1.0) as u32;
    let s1 = (g * 0.34).round().max(1.0) as u32;
    v += foam_noise([uv[0] * s0 as f32, uv[1] * s0 as f32], s0, 67) * 0.13;
    v += foam_noise([uv[0] * s1 as f32, uv[1] * s1 as f32], s1, 71) * 0.12;
    v
}

fn foam_noise(p: [f32; 2], period: u32, key: u32) -> f32 {
    let period = period.max(1);
    let c = [p[0].floor(), p[1].floor()];
    let f = [p[0] - c[0], p[1] - c[1]];
    let w0 = fade(f[0]);
    let w1 = fade(f[1]);
    let mut s = 0.0f32;
    for k in 0..4u32 {
        let o = [k & 1, k >> 1];
        let ix = floor_i32(c[0]) + o[0] as i32 + period as i32 * 64;
        let iz = floor_i32(c[1]) + o[1] as i32 + period as i32 * 64;
        let cell = [
            ix.rem_euclid(period as i32) as u32,
            iz.rem_euclid(period as i32) as u32,
        ];
        let ang = rand3(cell[0], cell[1], key)[0] * std::f32::consts::TAU;
        let g = ang.cos() * (f[0] - o[0] as f32) + ang.sin() * (f[1] - o[1] as f32);
        let u = lerp(1.0 - w0, w0, o[0] as f32) * lerp(1.0 - w1, w1, o[1] as f32);
        s += g * u;
    }
    s * 1.55
}

fn rand3(x: u32, z: u32, key: u32) -> [f32; 3] {
    let v = foam_pcg(x, z, key.wrapping_add(7919));
    [
        (v[0] >> 8) as f32 / 16_777_216.0,
        (v[1] >> 8) as f32 / 16_777_216.0,
        (v[2] >> 8) as f32 / 16_777_216.0,
    ]
}

fn foam_pcg(x: u32, y: u32, z: u32) -> [u32; 3] {
    let mut a = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    let mut b = y.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    let mut c = z.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    a = a.wrapping_add(b.wrapping_mul(c));
    b = b.wrapping_add(c.wrapping_mul(a));
    c = c.wrapping_add(a.wrapping_mul(b));
    a ^= a >> 16;
    b ^= b >> 16;
    c ^= c >> 16;
    a = a.wrapping_add(b.wrapping_mul(c));
    b = b.wrapping_add(c.wrapping_mul(a));
    c = c.wrapping_add(a.wrapping_mul(b));
    [a, b, c]
}

fn fade(t: f32) -> f32 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn floor_i32(x: f32) -> i32 {
    let f = x.floor();
    if f >= i32::MAX as f32 {
        i32::MAX
    } else if f <= i32::MIN as f32 {
        i32::MIN
    } else {
        f as i32
    }
}

#[cfg(test)]
mod tests {
    use super::super::WaterLook;
    use super::*;

    #[test]
    fn scatter_is_closed_at_zero_and_saturates_when_thick() {
        assert!(foam_scatter(0.0).abs() < 1.0e-6);
        assert!(foam_scatter(0.25).abs() < 1.0e-6);
        let thick = foam_scatter(3.0);
        assert!(thick > 0.9 && thick <= 1.0, "{thick}");
        let profile = foam_profile(1.0, 1.0);
        assert!(profile.spread > profile.mean * 0.2, "{profile:?}");
        assert!((foam_cap(0.0) - 1.0).abs() < 1.0e-3, "{}", foam_cap(0.0));
        assert!(foam_cap(1.0).abs() < 1.0e-6);
        assert!(foam_alive(0.0, 0.5) < 1.0e-5);
        assert!(foam_alive(1.0, 0.5) > 0.4);
    }

    #[test]
    fn packed_discs_do_not_overlap_on_the_torus() {
        let discs = pack_discs();
        let alive = discs.iter().filter(|d| d.radius > 0.0).count();
        assert!(alive > 8, "{alive}");
        assert!(discs.iter().any(|d| d.radius <= 0.0));
        let g = DISC_GRID as f32;
        for (i, a) in discs.iter().enumerate() {
            if a.radius <= 0.0 {
                continue;
            }
            for b in discs.iter().skip(i + 1) {
                if b.radius <= 0.0 {
                    continue;
                }
                let mut dx = (a.x - b.x).rem_euclid(g);
                let mut dz = (a.z - b.z).rem_euclid(g);
                if dx > g * 0.5 {
                    dx -= g;
                }
                if dz > g * 0.5 {
                    dz -= g;
                }
                let dist = dx.hypot(dz);
                let need = a.radius + b.radius;
                assert!(
                    dist + 1.0e-3 >= need,
                    "overlap {dist} < {need} at ({}, {}) and ({}, {})",
                    a.x,
                    a.z,
                    b.x,
                    b.z
                );
            }
        }
    }

    #[test]
    fn lace_rank_is_an_area_share() {
        let field = raster_lace(&pack_discs(), 32);
        let ranks = cdf_ranks(&field);
        assert!(field.iter().any(|v| *v < 0.45));
        assert!(field.iter().any(|v| *v > 0.55));
        let n = ranks.len() as f32;
        for t in [0.25f32, 0.5, 0.75] {
            let share = ranks.iter().filter(|r| **r <= t).count() as f32 / n;
            assert!((share - t).abs() < 0.04, "share {share} at {t}");
        }
    }

    #[test]
    fn one_density_has_white_foam_and_holes() {
        let mut white = 0u32;
        let mut holes = 0u32;
        for j in 0..24 {
            for i in 0..24 {
                let c = foam_cover(1.0, i as f32 * 0.37, j as f32 * 0.41 + 2.0);
                if c > 0.55 {
                    white += 1;
                }
                if c < 0.05 {
                    holes += 1;
                }
            }
        }
        assert!(white > 8, "white {white}");
        assert!(holes > 8, "holes {holes}");
        assert!(foam_cover(0.0, 1.0, 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn drawn_lace_rank_matches_its_knots() {
        let measured = measure_lace_knots();
        for (i, (a, b)) in LACE_KNOTS.iter().zip(measured).enumerate() {
            assert!(
                (a - b).abs() < 5.0e-3,
                "knot {i}: const {a} measured {b} ({measured:?})"
            );
        }
        // The same 16×16 cells the knots were fit on. Rank t covers about that share of them.
        let mut train = Vec::with_capacity(16 * 16 * 8 * 8);
        for tile_z in 0..16u32 {
            for tile_x in 0..16u32 {
                for j in 0..8u32 {
                    for i in 0..8u32 {
                        let x = (tile_x as f32 + (i as f32 + 0.5) / 8.0) * LACE_TILE;
                        let z = (tile_z as f32 + (j as f32 + 0.5) / 8.0) * LACE_TILE;
                        train.push(foam_lace_rank(procedural_raw(x, z)));
                    }
                }
            }
        }
        let n = train.len() as f32;
        for t in [0.25f32, 0.5, 0.75] {
            let share = train.iter().filter(|r| **r <= t).count() as f32 / n;
            assert!((share - t).abs() < 0.02, "lattice share {share} at {t}");
        }
        // Another block of cells, off that square. One cell is one bowl, so the block is wide.
        let mut hold = Vec::with_capacity(12 * 12 * 8 * 8);
        for tile_z in 0..12u32 {
            for tile_x in 0..12u32 {
                for j in 0..8u32 {
                    for i in 0..8u32 {
                        let x = (tile_x as f32 + (i as f32 + 0.3) / 8.0) * LACE_TILE + 200.0;
                        let z = (tile_z as f32 + (j as f32 + 0.3) / 8.0) * LACE_TILE - 30.0;
                        hold.push(foam_lace_rank(procedural_raw(x, z)));
                    }
                }
            }
        }
        let hn = hold.len() as f32;
        for t in [0.25f32, 0.5, 0.75] {
            let share = hold.iter().filter(|r| **r <= t).count() as f32 / hn;
            assert!((share - t).abs() < 0.08, "procedural share {share} at {t}");
        }
    }

    #[test]
    fn cove_keeps_sand_in_the_shallows_and_goes_blue_past_the_reef() {
        let cove = WaterLook::cove();
        assert_eq!(WaterLook::default(), WaterLook::clear_stream());
        assert_ne!(cove.absorption, WaterLook::ocean().absorption);
        assert_eq!(WaterLook::ocean().absorption, [0.42, 0.07, 0.03]);
        assert_eq!(WaterLook::lake().scattering, 0.25);
        assert_eq!(WaterLook::clear_stream().absorption, [0.3, 0.1, 0.09]);
        let trans = |metres: f32, look: WaterLook, ch: usize| {
            (-(look.absorption[ch] + look.scattering) * metres).exp()
        };
        for ch in 0..3 {
            assert!(
                trans(0.45, cove, ch) > 0.75,
                "shallow ch {ch} {}",
                trans(0.45, cove, ch)
            );
        }
        assert!(trans(18.0, cove, 0) < 0.05, "deep red {}", trans(18.0, cove, 0));
        assert!(trans(18.0, cove, 2) > 0.3, "deep blue {}", trans(18.0, cove, 2));
        assert!(trans(18.0, cove, 2) > trans(18.0, cove, 0));
        cove.validate().expect("cove");
    }

    #[test]
    fn cove_transmittance_keeps_shallow_bed_and_reaches_cove_color_at_depth() {
        let cove = WaterLook::cove();
        let sand = [0.76f32, 0.71, 0.52];
        // At zero depth the water column applies no veil: transmittance is 1 and in-scatter is 0.
        assert_eq!(cove.transmittance(0.0, 0.5), [1.0, 1.0, 1.0]);
        assert_eq!(cove.column_inscatter(0.0, 0.5), [0.0, 0.0, 0.0]);
        assert_eq!(cove.transmitted_bed(sand, 0.0, 0.5), sand);

        // At 0.05 m (5 cm) depth across both steep and grazing views, transmittance stays > 0.93,
        // in-scatter stays < 0.003, and the bed colour stays within 0.05 (green/blue within 0.01).
        for cos_v in [0.9f32, 0.5, 0.1] {
            let t = cove.transmittance(0.05, cos_v);
            let inc = cove.column_inscatter(0.05, cos_v);
            let out = cove.transmitted_bed(sand, 0.05, cos_v);
            for ch in 0..3 {
                assert!(t[ch] > 0.93, "0.05 m cos_v={cos_v} ch {ch} trans {}", t[ch]);
                assert!(
                    inc[ch] < 0.003,
                    "0.05 m cos_v={cos_v} ch {ch} inscatter {}",
                    inc[ch]
                );
                let tol = if ch == 0 { 0.05 } else { 0.01 };
                assert!(
                    (out[ch] - sand[ch]).abs() < tol,
                    "0.05 m cos_v={cos_v} ch {ch}: out {} vs sand {} (tol {tol})",
                    out[ch],
                    sand[ch]
                );
            }
        }

        // At 5 m depth red is nearly extinguished (< 0.01) while green/blue carry the cove colour.
        let t5 = cove.transmittance(5.0, 0.5);
        let out5 = cove.transmitted_bed(sand, 5.0, 0.5);
        assert!(t5[0] < 0.01, "5 m red trans {}", t5[0]);
        assert!(t5[2] > 0.45 && t5[2] > t5[1], "5 m trans {t5:?}");
        assert!(out5[0] < 0.02, "5 m red out {out5:?}");
        assert!(out5[2] > out5[1] && out5[2] > 0.35, "5 m cove out {out5:?}");

        // Monotonic with depth: transmittance falls and in-scatter rises.
        let t05 = cove.transmittance(0.05, 0.5);
        let t45 = cove.transmittance(0.45, 0.5);
        let i05 = cove.column_inscatter(0.05, 0.5);
        let i5 = cove.column_inscatter(5.0, 0.5);
        for ch in 0..3 {
            assert!(t05[ch] > t45[ch] && t45[ch] > t5[ch]);
            assert!(i05[ch] < i5[ch]);
        }

        // Existing presets remain untouched.
        assert_eq!(WaterLook::default(), WaterLook::clear_stream());
        assert_eq!(WaterLook::ocean().wet_width, 3.0);
        assert_eq!(WaterLook::ocean().scattering, 0.12);
        assert_eq!(WaterLook::cove().wet_width, 0.8);
    }

    #[test]
    fn shore_field_keeps_dry_flats_dry_and_shallow_height_identical_under_tile_blend() {
        use super::super::ocean::FftOcean;
        use super::super::shore::{ShoreBakeDesc, ShoreField};
        use super::super::swell::Swell;
        use super::super::{WaterBody, WaterClock};

        let level = -0.1f32;
        let bed = |_x: f32, z: f32| -> f32 {
            if z < 0.0 {
                level + 0.35
            } else if z < 20.0 {
                level - 0.05 - 0.02 * z
            } else if z < 44.0 {
                let t = (z - 20.0) / 24.0;
                let s = t * t * (3.0 - 2.0 * t);
                (level - 0.45) + (-25.55) * s
            } else {
                level - 26.0
            }
        };
        let field = ShoreField::bake(
            &ShoreBakeDesc {
                level,
                min: [-64.0, -32.0],
                max: [64.0, 96.0],
                cell: 1.0,
                period: 8.0,
            },
            bed,
        )
        .expect("bake shore");
        let make_sea = |tile_blend: bool| {
            let mut sea = WaterBody::plane([0.0, level, 0.0], [1000.0, 1000.0], WaterLook::cove());
            sea.swell = Some(Swell::open_sea([0.2, 1.0], 0.08, 8.0, 6));
            sea.ocean = Some(FftOcean {
                wind_speed: 12.0,
                wind_direction: [0.2, 1.0],
                seed: 11,
                tile_blend,
                ..FftOcean::default()
            });
            sea
        };
        let off = make_sea(false);
        let on = make_sea(true);
        let clock = WaterClock {
            tick: 3600,
            ..WaterClock::default()
        };
        // Dry flats stay dry regardless of tile_blend.
        for z in [-10.0f32, -5.0, -2.0] {
            assert!(off.surface_on(0.0, z, &clock, Some(&field)).is_none());
            assert!(on.surface_on(0.0, z, &clock, Some(&field)).is_none());
        }
        // Shallow sand flats (inside shore_end = 3 m) keep identical height under tile_blend.
        for z in [2.0f32, 6.0, 12.0, 18.0] {
            let s0 = off.surface_on(0.0, z, &clock, Some(&field)).expect("shallow off");
            let s1 = on.surface_on(0.0, z, &clock, Some(&field)).expect("shallow on");
            assert!(
                (s0.height - s1.height).abs() < 1.0e-5,
                "shallow z={z}: off {} vs on {}",
                s0.height,
                s1.height
            );
        }
        // Deep water past the reef (depth >= shore_start = 24 m) still rides the blended ocean.
        let mut deep_moved = false;
        for z in [60.0f32, 70.0, 80.0, 90.0] {
            let s0 = off.surface_on(0.0, z, &clock, Some(&field)).expect("deep off");
            let s1 = on.surface_on(0.0, z, &clock, Some(&field)).expect("deep on");
            if (s0.height - s1.height).abs() > 1.0e-3 {
                deep_moved = true;
            }
        }
        assert!(
            deep_moved,
            "deep ocean past the reef should still apply tile_blend"
        );
    }

    #[test]
    fn shader_lists_the_foam_and_blend_constants() {
        let shader = include_str!("water_body.wgsl");
        for (name, value) in [
            ("TILE_CELL_SCALE", "1.31"),
            ("TILE_WEIGHT_CUT", "0.22"),
            ("LACE_TILE", "6.4"),
            ("foam_scatter", "3.2"),
        ] {
            assert!(shader.contains(value), "{name} ({value}) missing from the shader");
        }
        assert!(shader.contains("fn foam_look_cover("));
        assert!(shader.contains("fn foam_profile_mean("));
        assert!(shader.contains("fn ocean_blend_weight("));
        assert!(shader.contains("fn slope_cov_trace("));
        for (i, knot) in LACE_KNOTS.iter().enumerate() {
            let key = format!("const LACE_K{i}: f32 = ");
            let rest = shader.split(&key).nth(1).unwrap_or("");
            let literal = rest.split(';').next().unwrap_or("").trim();
            let parsed: f32 = literal.parse().unwrap_or(f32::NAN);
            assert!(
                (parsed - knot).abs() < 1.0e-5,
                "LACE_K{i} shader `{literal}` const {knot}"
            );
        }
    }
}
