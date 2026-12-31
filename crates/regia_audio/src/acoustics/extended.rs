// SPDX-License-Identifier: MPL-2.0
//! Extended sources (ADR-11235 § 1): a creek, a river bank or a shore as a *line* emitter along a
//! polyline, a grass field or a tree line as an *area* emitter over a polygon.
//!
//! What a listener hears of one is a pure function of the shape and the listener position
//! ([`ExtendedSource::hear`]):
//!
//! - **Nearest point**: the voice is placed at the closest point of the shape (so panning,
//!   distance rolloff, occlusion and the medium all see the right place).
//! - **Level**: the incoherent line integral of `1/r²` over the shape (for a straight segment the
//!   closed form `(atan(b/h) − atan(a/h)) / h`, Kuttruff, *Acoustics: An Introduction*, § on line
//!   sources), normalised so that at [`ExtendedSource::reference_m`] from a long line the level
//!   equals the sound's authored level at that distance. A long creek falls 3 dB per doubling of
//!   distance near it and 6 dB far away, like a real one; the difference from a point at the
//!   nearest point is [`ExtendedHearing::gain_db`].
//! - **Spread**: the angle the part of the shape within twice the nearest distance subtends
//!   (points beyond are at least 6 dB down), as a fraction of 180°: a point far away, wide and
//!   enveloping on the bank ([`ExtendedHearing::spread`]).
//! - **Variation**: every [`ExtendedSource::variation_cell_m`] of arc length (or area cell) has a
//!   seeded level and pitch offset, interpolated smoothly along the shape, and the decorrelated
//!   taps ([`ExtendedHearing::taps`]) sit on different cells, so walking along a long creek never
//!   sounds like one looping point.
//!
//! Cost: segments are grouped into chunks of [`CHUNK`] with a bounding sphere; the nearest-point
//! search skips chunks farther than the best so far and the level integral skips chunks beyond
//! the emitter's range. [`ExtendedHearing::segments_tested`] reports the work.

use regia_core::math::Vec3;
use serde::{Deserialize, Serialize};

/// Segments per culling chunk.
pub const CHUNK: usize = 16;

/// Most decorrelated taps an evaluation returns.
pub const MAX_TAPS: usize = 5;

/// Most area samples an area source keeps (a 16 × 16 grid over its bounds).
pub const MAX_AREA_SAMPLES: usize = 256;

/// The nearest distance never counts as less than this (metres): standing in the creek is loud,
/// not infinite.
const MIN_DISTANCE_M: f32 = 0.25;

/// The shape of an extended source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtendedShape {
    /// A polyline (creek, river bank, shore, road).
    Line {
        /// The points in order, world space.
        points: Vec<[f32; 3]>,
        /// Joins the last point back to the first (a lake shore).
        #[serde(default)]
        closed: bool,
    },
    /// A polygon in the horizontal plane at the points' mean height (grass field, tree line).
    Area {
        /// The outline in order, world space.
        polygon: Vec<[f32; 3]>,
    },
}

/// An extended source: its shape and how it sounds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtendedSource {
    /// The shape.
    pub shape: ExtendedShape,
    /// Distance from a long line (or above a wide area) at which its level equals the sound's
    /// authored level at that distance from a point, metres (default 2).
    pub reference_m: f32,
    /// Largest level boost over a point at the nearest point, dB (default 18).
    pub max_gain_db: f32,
    /// Depth of the per-cell level variation, ± dB (default 3).
    pub variation_db: f32,
    /// Depth of the per-cell pitch variation, ± fraction (default 0.02).
    pub variation_pitch: f32,
    /// Arc length (or area cell size) between independent variation values, metres (default 8).
    pub variation_cell_m: f32,
    /// Seed of the variation.
    pub seed: u64,
    /// Decorrelated taps per evaluation, 1..=[`MAX_TAPS`] (default 3).
    pub taps: usize,
}

impl ExtendedSource {
    /// Whether this is `other` with `taps` in place of its own tap count.
    pub(crate) fn same_with_taps(&self, other: &Self, taps: usize) -> bool {
        let Self {
            shape,
            reference_m,
            max_gain_db,
            variation_db,
            variation_pitch,
            variation_cell_m,
            seed,
            taps: _,
        } = other;
        self.taps == taps
            && self.shape == *shape
            && self.reference_m == *reference_m
            && self.max_gain_db == *max_gain_db
            && self.variation_db == *variation_db
            && self.variation_pitch == *variation_pitch
            && self.variation_cell_m == *variation_cell_m
            && self.seed == *seed
    }

    /// A line source along `points` with the default tuning.
    pub fn line(points: impl IntoIterator<Item = Vec3>) -> Self {
        Self::with_shape(ExtendedShape::Line {
            points: points.into_iter().map(|p| p.to_array()).collect(),
            closed: false,
        })
    }

    /// An area source over `polygon` with the default tuning.
    pub fn area(polygon: impl IntoIterator<Item = Vec3>) -> Self {
        Self::with_shape(ExtendedShape::Area {
            polygon: polygon.into_iter().map(|p| p.to_array()).collect(),
        })
    }

    /// A source of `shape` with the default tuning.
    pub fn with_shape(shape: ExtendedShape) -> Self {
        Self {
            shape,
            reference_m: 2.0,
            max_gain_db: 18.0,
            variation_db: 3.0,
            variation_pitch: 0.02,
            variation_cell_m: 8.0,
            seed: 0x5eed,
            taps: 3,
        }
    }

    /// The same source with `seed`.
    #[must_use]
    pub fn seeded(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Prepares the shape for evaluation: segments, chunks, area samples. `None` for a shape with
    /// fewer than two points (line) or three (area), or a non-finite point.
    pub fn prepare(&self) -> Option<PreparedSource> {
        PreparedSource::new(self)
    }
}

/// One decorrelated tap of an extended source: a point on the shape with its own variation cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExtendedTap {
    /// Where the tap sits, world space.
    pub position: Vec3,
    /// Its share of the source's energy at the listener (taps sum to 1).
    pub weight: f32,
    /// The variation cell it sits on (seeds its generator: a different "phase" per cell).
    pub cell: i64,
    /// The cell's level offset, dB.
    pub variation_db: f32,
    /// The cell's pitch multiplier.
    pub pitch: f32,
}

/// What a listener hears of an extended source.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtendedHearing {
    /// The closest point of the shape.
    pub nearest: Vec3,
    /// Distance to it, metres (at least 0.25).
    pub distance: f32,
    /// Arc length of the nearest point along a line (0 for an area), metres.
    pub along_m: f32,
    /// Whether the listener stands over an area source.
    pub inside: bool,
    /// Angular spread 0 (a point) ..= 1 (all around).
    pub spread: f32,
    /// Level over a point source at the nearest point, dB.
    pub gain_db: f32,
    /// Smooth per-cell level offset at the nearest point, dB.
    pub variation_db: f32,
    /// Smooth per-cell pitch multiplier at the nearest point.
    pub pitch: f32,
    /// Decorrelated taps around the nearest point (the first is the nearest point itself).
    pub taps: Vec<ExtendedTap>,
    /// Segments (or area samples) the evaluation looked at.
    pub segments_tested: usize,
}

#[derive(Clone, Copy, Debug)]
struct Segment {
    a: Vec3,
    b: Vec3,
    /// Arc length at `a`.
    s0: f32,
}

#[derive(Clone, Copy, Debug)]
struct Chunk {
    center: Vec3,
    radius: f32,
    first: usize,
    end: usize,
}

/// An [`ExtendedSource`] ready to evaluate (segments and chunks built once).
#[derive(Clone, Debug)]
pub struct PreparedSource {
    source: ExtendedSource,
    segments: Vec<Segment>,
    chunks: Vec<Chunk>,
    total_m: f32,
    /// Area: the outline in xz, its height, the samples `(point, cell area)`.
    polygon: Vec<[f32; 2]>,
    height: f32,
    samples: Vec<(Vec3, f32)>,
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// A seeded value in −1..=1 for `cell` (`salt` separates level from pitch).
fn cell_value(seed: u64, cell: i64, salt: u64) -> f32 {
    let h = splitmix(seed ^ splitmix(cell as u64 ^ salt.rotate_left(17)));
    ((h >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
}

/// The smooth (cosine-interpolated) variation at arc position `s`.
fn smooth_value(seed: u64, s: f32, cell_m: f32, salt: u64) -> f32 {
    let cell_m = if cell_m.is_finite() && cell_m > 0.1 {
        cell_m
    } else {
        8.0
    };
    let x = s / cell_m;
    let i = x.floor();
    let t = x - i;
    let w = 0.5 - 0.5 * (t * std::f32::consts::PI).cos();
    let i = i as i64;
    cell_value(seed, i, salt) * (1.0 - w) + cell_value(seed, i + 1, salt) * w
}

fn closest_on_segment(p: Vec3, a: Vec3, b: Vec3) -> (Vec3, f32) {
    let ab = b - a;
    let len2 = ab.length_squared();
    let t = if len2 > 1e-12 {
        ((p - a).dot(ab) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (a + ab * t, t)
}

fn point_in_polygon(p: [f32; 2], poly: &[[f32; 2]]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let (pi, pj) = (poly[i], poly[j]);
        if (pi[1] > p[1]) != (pj[1] > p[1]) {
            let x = pj[0] + (p[1] - pj[1]) * (pi[0] - pj[0]) / (pi[1] - pj[1]);
            if p[0] < x {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// The largest angle (radians, ≤ π) between any two directions in `dirs` (unit vectors).
fn angular_span(dirs: &[Vec3]) -> f32 {
    let mut span = 0.0f32;
    for (i, a) in dirs.iter().enumerate() {
        for b in &dirs[i + 1..] {
            span = span.max(a.dot(*b).clamp(-1.0, 1.0).acos());
        }
    }
    span
}

impl PreparedSource {
    fn new(source: &ExtendedSource) -> Option<Self> {
        let finite = |p: &[f32; 3]| p.iter().all(|c| c.is_finite());
        let mut out = Self {
            source: source.clone(),
            segments: Vec::new(),
            chunks: Vec::new(),
            total_m: 0.0,
            polygon: Vec::new(),
            height: 0.0,
            samples: Vec::new(),
        };
        let line_points: Vec<Vec3> = match &source.shape {
            ExtendedShape::Line { points, closed } => {
                if points.len() < 2 || !points.iter().all(finite) {
                    return None;
                }
                let mut pts: Vec<Vec3> = points.iter().map(|p| Vec3::from_array(*p)).collect();
                if *closed {
                    pts.push(pts[0]);
                }
                pts
            }
            ExtendedShape::Area { polygon } => {
                if polygon.len() < 3 || !polygon.iter().all(finite) {
                    return None;
                }
                out.height = polygon.iter().map(|p| p[1]).sum::<f32>() / polygon.len() as f32;
                out.polygon = polygon.iter().map(|p| [p[0], p[2]]).collect();
                let mut pts: Vec<Vec3> = polygon
                    .iter()
                    .map(|p| Vec3::new(p[0], out.height, p[2]))
                    .collect();
                pts.push(pts[0]);
                pts
            }
        };
        let mut s = 0.0;
        for w in line_points.windows(2) {
            out.segments.push(Segment {
                a: w[0],
                b: w[1],
                s0: s,
            });
            s += w[0].distance(w[1]);
        }
        out.total_m = s;
        for (k, group) in out.segments.chunks(CHUNK).enumerate() {
            let mut lo = Vec3::splat(f32::INFINITY);
            let mut hi = Vec3::splat(f32::NEG_INFINITY);
            for seg in group {
                lo = lo.min(seg.a.min(seg.b));
                hi = hi.max(seg.a.max(seg.b));
            }
            let center = (lo + hi) * 0.5;
            out.chunks.push(Chunk {
                center,
                radius: (hi - lo).length() * 0.5,
                first: k * CHUNK,
                end: k * CHUNK + group.len(),
            });
        }
        if !out.polygon.is_empty() {
            out.build_samples();
        }
        Some(out)
    }

    fn build_samples(&mut self) {
        let (mut lo, mut hi) = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
        for p in &self.polygon {
            lo = [lo[0].min(p[0]), lo[1].min(p[1])];
            hi = [hi[0].max(p[0]), hi[1].max(p[1])];
        }
        let n = 16usize;
        let dx = (hi[0] - lo[0]) / n as f32;
        let dz = (hi[1] - lo[1]) / n as f32;
        let cell = dx * dz;
        for i in 0..n {
            for j in 0..n {
                let p = [lo[0] + (i as f32 + 0.5) * dx, lo[1] + (j as f32 + 0.5) * dz];
                if point_in_polygon(p, &self.polygon) {
                    self.samples.push((Vec3::new(p[0], self.height, p[1]), cell));
                }
            }
        }
        debug_assert!(self.samples.len() <= MAX_AREA_SAMPLES);
    }

    /// The source this was prepared from.
    pub fn source(&self) -> &ExtendedSource {
        &self.source
    }

    /// Total length of the polyline (or perimeter of the area), metres.
    pub fn length_m(&self) -> f32 {
        self.total_m
    }

    /// The closest point of the outline/polyline to `p`, its arc length, the distance, and how
    /// many segments were tested.
    fn nearest_on_line(&self, p: Vec3) -> (Vec3, f32, f32, usize) {
        let mut best = (self.segments[0].a, 0.0, f32::INFINITY);
        let mut tested = 0;
        // Visit chunks nearest first so the bound prunes early.
        let mut order: Vec<(f32, usize)> = self
            .chunks
            .iter()
            .enumerate()
            .map(|(i, c)| ((c.center.distance(p) - c.radius).max(0.0), i))
            .collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (lower, i) in order {
            if lower > best.2 {
                break;
            }
            let c = self.chunks[i];
            for seg in &self.segments[c.first..c.end] {
                tested += 1;
                let (q, t) = closest_on_segment(p, seg.a, seg.b);
                let d = q.distance(p);
                if d < best.2 {
                    best = (q, seg.s0 + t * seg.a.distance(seg.b), d);
                }
            }
        }
        (best.0, best.1, best.2, tested)
    }

    /// The point at arc length `s` (clamped to the line).
    fn point_at(&self, s: f32) -> Vec3 {
        let s = s.clamp(0.0, self.total_m);
        let i = self.segments.partition_point(|seg| seg.s0 <= s).saturating_sub(1);
        let seg = self.segments[i];
        let len = seg.a.distance(seg.b);
        if len < 1e-6 {
            return seg.a;
        }
        seg.a.lerp(seg.b, ((s - seg.s0) / len).clamp(0.0, 1.0))
    }

    /// The `1/r²` line integral from `p` over every segment within `range_m` (chunk-culled).
    fn line_integral(&self, p: Vec3, range_m: f32) -> (f32, usize) {
        let mut sum = 0.0;
        let mut tested = 0;
        for c in &self.chunks {
            if c.center.distance(p) - c.radius > range_m {
                continue;
            }
            for seg in &self.segments[c.first..c.end] {
                tested += 1;
                let ab = seg.b - seg.a;
                let len = ab.length();
                if len < 1e-6 {
                    continue;
                }
                let u = ab / len;
                let a = (seg.a - p).dot(u);
                let b = a + len;
                let foot = seg.a - u * a;
                let h = foot.distance(p).max(MIN_DISTANCE_M);
                sum += ((b / h).atan() - (a / h).atan()) / h;
            }
        }
        (sum, tested)
    }

    /// What a listener at `listener` hears; segments beyond `range_m` (the emitter's
    /// `max_distance`) are skipped in the level integral.
    pub fn hear(&self, listener: Vec3, range_m: f32) -> ExtendedHearing {
        let src = &self.source;
        let range_m = if range_m.is_finite() && range_m > 0.0 {
            range_m
        } else {
            f32::INFINITY
        };
        let reference = if src.reference_m.is_finite() && src.reference_m > 0.01 {
            src.reference_m
        } else {
            2.0
        };
        let cell_m = src.variation_cell_m;
        let taps = src.taps.clamp(1, MAX_TAPS);
        let (nearest, along, raw_d, mut tested) = self.nearest_on_line(listener);
        if self.polygon.is_empty() {
            let d = raw_d.max(MIN_DISTANCE_M);
            let (integral, more) = self.line_integral(listener, range_m);
            tested += more;
            // λ = 1 / (π reference): a long line at the reference distance matches a point there.
            let ratio = integral / (std::f32::consts::PI * reference) * d * d;
            let gain_db = (10.0 * ratio.max(1e-6).log10()).clamp(-12.0, src.max_gain_db.max(0.0));
            // Spread: the part of the line within 2d of the listener.
            let window = 2.0 * d;
            let mut dirs = vec![(nearest - listener).normalize_or_zero()];
            for sign in [-1.0f32, 1.0] {
                // Walk out in 16 steps up to √3 d (where a straight line reaches 2d).
                let mut last = nearest;
                for k in 1..=16 {
                    let q = self.point_at(along + sign * k as f32 * (window / 16.0));
                    if q.distance(listener) > window {
                        break;
                    }
                    last = q;
                }
                dirs.push((last - listener).normalize_or_zero());
            }
            let spread = if raw_d < MIN_DISTANCE_M {
                1.0
            } else {
                (angular_span(&dirs) / std::f32::consts::PI).clamp(0.0, 1.0)
            };
            let tap_list = self.line_taps(listener, along, d, taps);
            return ExtendedHearing {
                nearest,
                distance: d,
                along_m: along,
                inside: false,
                spread,
                gain_db,
                variation_db: src.variation_db * smooth_value(src.seed, along, cell_m, 1),
                pitch: 1.0 + src.variation_pitch * smooth_value(src.seed, along, cell_m, 2),
                taps: tap_list,
                segments_tested: tested,
            };
        }
        // Area.
        let inside = point_in_polygon([listener.x, listener.z], &self.polygon);
        let (nearest, d_raw) = if inside {
            let q = Vec3::new(listener.x, self.height, listener.z);
            (q, (listener.y - self.height).abs())
        } else {
            (nearest, raw_d)
        };
        let d = d_raw.max(MIN_DISTANCE_M);
        let mut integral = 0.0;
        let mut dirs = Vec::new();
        for (q, area) in &self.samples {
            let r2 = q.distance_squared(listener).max(0.25);
            if r2.sqrt() > range_m {
                continue;
            }
            integral += area / r2;
            if r2.sqrt() <= 2.0 * d.max(1.0) {
                dirs.push((*q - listener).normalize_or_zero());
            }
        }
        tested += self.samples.len();
        // σ such that `reference` above a disc of radius 10·reference matches a point there:
        // ∫ disc = π ln(1 + 100).
        let sigma = 1.0 / (std::f32::consts::PI * 101.0f32.ln() * reference * reference);
        let ratio = sigma * integral * d * d;
        let gain_db = (10.0 * ratio.max(1e-6).log10()).clamp(-12.0, src.max_gain_db.max(0.0));
        let spread = if inside {
            1.0
        } else {
            dirs.push((nearest - listener).normalize_or_zero());
            (angular_span(&dirs) / std::f32::consts::PI).clamp(0.0, 1.0)
        };
        let cell = (nearest.x / cell_m.max(0.1)).floor() as i64 * 7919
            + (nearest.z / cell_m.max(0.1)).floor() as i64;
        let tap = ExtendedTap {
            position: nearest,
            weight: 1.0,
            cell,
            variation_db: src.variation_db * cell_value(src.seed, cell, 1),
            pitch: 1.0 + src.variation_pitch * cell_value(src.seed, cell, 2),
        };
        ExtendedHearing {
            nearest,
            distance: d,
            along_m: 0.0,
            inside,
            spread,
            gain_db,
            variation_db: tap.variation_db,
            pitch: tap.pitch,
            taps: vec![tap],
            segments_tested: tested,
        }
    }

    /// Fan targets for occlusion: `count` points of a line that carry equal shares of its energy at
    /// `listener` within ±60° of the perpendicular (the 2d window): arc offsets `d tan θ` with `θ`
    /// uniform, the nearest point first, then alternating sides (clamped at the ends). Empty for an
    /// area source (its occlusion samples a disk around the nearest point).
    pub fn occlusion_targets(&self, listener: Vec3, count: usize) -> Vec<Vec3> {
        if !self.polygon.is_empty() || count == 0 {
            return Vec::new();
        }
        let (_, along, raw_d, _) = self.nearest_on_line(listener);
        let d = raw_d.max(MIN_DISTANCE_M);
        let theta_max = std::f32::consts::FRAC_PI_3;
        (0..count)
            .map(|k| {
                // 0, +1, −1, +2, −2, … steps of the uniform angle grid centred on 0.
                let step = k.div_ceil(2) as f32 * if k % 2 == 1 { 1.0 } else { -1.0 };
                let theta = (step * 2.0 * theta_max / count as f32).clamp(-theta_max, theta_max);
                self.point_at(along + d * theta.tan())
            })
            .collect()
    }

    /// Taps: the nearest point, then alternating points at ± spacing along the line, each on its
    /// own variation cell, weighted by `1/r²` and normalised.
    fn line_taps(&self, listener: Vec3, along: f32, d: f32, taps: usize) -> Vec<ExtendedTap> {
        let src = &self.source;
        let cell_m = if src.variation_cell_m.is_finite() && src.variation_cell_m > 0.1 {
            src.variation_cell_m
        } else {
            8.0
        };
        let spacing = d.clamp(2.0, 25.0).max(cell_m * 0.5);
        let mut out = Vec::with_capacity(taps);
        for k in 0..taps {
            let step = k.div_ceil(2) as f32 * if k % 2 == 1 { -1.0 } else { 1.0 };
            let s = (along + step * spacing).clamp(0.0, self.total_m);
            let position = self.point_at(s);
            let cell = (s / cell_m).floor() as i64;
            let r2 = position
                .distance_squared(listener)
                .max(MIN_DISTANCE_M * MIN_DISTANCE_M);
            out.push(ExtendedTap {
                position,
                weight: 1.0 / r2,
                cell,
                variation_db: src.variation_db * smooth_value(src.seed, s, cell_m, 1),
                pitch: 1.0 + src.variation_pitch * smooth_value(src.seed, s, cell_m, 2),
            });
        }
        let total: f32 = out.iter().map(|t| t.weight).sum();
        if total > 0.0 {
            for t in &mut out {
                t.weight /= total;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creek(len: f32) -> PreparedSource {
        let n = 40;
        ExtendedSource::line((0..=n).map(|i| Vec3::new(-len * 0.5 + len * i as f32 / n as f32, 0.0, 0.0)))
            .prepare()
            .expect("valid line")
    }

    #[test]
    fn nearest_point_follows_the_listener_along_the_line() {
        let src = creek(60.0);
        for x in [-20.0f32, 0.0, 13.0] {
            let h = src.hear(Vec3::new(x, 0.0, 5.0), 200.0);
            assert!(
                (h.nearest - Vec3::new(x, 0.0, 0.0)).length() < 1e-3,
                "{:?}",
                h.nearest
            );
            assert!((h.distance - 5.0).abs() < 1e-3);
            assert!((h.along_m - (x + 30.0)).abs() < 1e-2);
        }
        // Past the end: the end point.
        let h = src.hear(Vec3::new(50.0, 0.0, 0.0), 200.0);
        assert!((h.nearest.x - 30.0).abs() < 1e-3 && (h.distance - 20.0).abs() < 1e-3);
    }

    #[test]
    fn a_long_line_falls_three_db_per_doubling_near_and_six_far() {
        let src = creek(400.0);
        let level = |d: f32| {
            let h = src.hear(Vec3::new(0.0, 0.0, d), 10_000.0);
            // Point-source level at the nearest distance plus the line gain.
            -20.0 * d.log10() + h.gain_db
        };
        let near = level(4.0) - level(8.0);
        assert!((near - 3.0).abs() < 0.4, "near-field drop {near}");
        let far = level(2000.0) - level(4000.0);
        assert!((far - 6.0).abs() < 0.4, "far-field drop {far}");
        // At the reference distance from a long line: the authored level.
        let h = src.hear(Vec3::new(0.0, 0.0, 2.0), 10_000.0);
        assert!(h.gain_db.abs() < 0.3, "{}", h.gain_db);
    }

    #[test]
    fn spread_widens_as_the_listener_approaches() {
        let src = creek(60.0);
        let far = src.hear(Vec3::new(0.0, 0.0, 300.0), 1000.0).spread;
        let mid = src.hear(Vec3::new(0.0, 0.0, 20.0), 1000.0).spread;
        let near = src.hear(Vec3::new(0.0, 0.0, 2.0), 1000.0).spread;
        let on = src.hear(Vec3::new(0.0, 0.0, 0.0), 1000.0).spread;
        assert!(far < 0.15, "far {far}");
        assert!(far < mid && mid <= near, "{far} {mid} {near}");
        assert!(near > 0.6, "near {near}");
        assert_eq!(on, 1.0);
    }

    #[test]
    fn variation_is_smooth_seeded_and_differs_along_the_line() {
        let src = creek(200.0);
        let mut prev = src.hear(Vec3::new(-90.0, 0.0, 3.0), 500.0).variation_db;
        let mut distinct = std::collections::BTreeSet::new();
        for i in 1..1800 {
            let x = -90.0 + i as f32 * 0.1;
            let h = src.hear(Vec3::new(x, 0.0, 3.0), 500.0);
            assert!(
                (h.variation_db - prev).abs() < 0.2,
                "a 10 cm step changed {}",
                h.variation_db - prev
            );
            assert!(h.variation_db.abs() <= 3.0 + 1e-4 && (h.pitch - 1.0).abs() <= 0.02 + 1e-6);
            prev = h.variation_db;
            distinct.insert((h.variation_db * 10.0).round() as i32);
            // Taps sit on different cells and their weights sum to 1.
            let cells: std::collections::BTreeSet<i64> = h.taps.iter().map(|t| t.cell).collect();
            assert!(cells.len() >= 2, "taps share one cell at x={x}");
            let w: f32 = h.taps.iter().map(|t| t.weight).sum();
            assert!((w - 1.0).abs() < 1e-4);
        }
        assert!(distinct.len() > 10, "the level varies along the creek");
        // Same seed, same answer; another seed, another creek.
        let a = src.hear(Vec3::new(5.0, 0.0, 3.0), 500.0);
        let b = src.hear(Vec3::new(5.0, 0.0, 3.0), 500.0);
        assert_eq!(a, b);
        let other = ExtendedSource::line([Vec3::new(-100.0, 0.0, 0.0), Vec3::new(100.0, 0.0, 0.0)])
            .seeded(99)
            .prepare()
            .expect("line");
        assert_ne!(
            other.hear(Vec3::new(5.0, 0.0, 3.0), 500.0).variation_db,
            a.variation_db
        );
    }

    #[test]
    fn occlusion_targets_spread_along_the_line_by_equal_energy() {
        let src = creek(400.0);
        let t = src.occlusion_targets(Vec3::new(0.0, 0.0, 10.0), 8);
        assert_eq!(t.len(), 8);
        assert!(t[0].x.abs() < 1e-3, "the nearest point first");
        // Every target within the ±60° window (|x| ≤ √3 d), on both sides.
        assert!(t.iter().all(|p| p.x.abs() <= 10.0 * 3f32.sqrt() + 1e-3));
        assert!(t.iter().any(|p| p.x > 5.0) && t.iter().any(|p| p.x < -5.0));
        // Equal energy: farther targets are spaced wider.
        let mut xs: Vec<f32> = t.iter().map(|p| p.x).filter(|x| *x >= 0.0).collect();
        xs.sort_by(f32::total_cmp);
        assert!(xs.windows(3).all(|w| w[2] - w[1] > w[1] - w[0]), "{xs:?}");
        let area = ExtendedSource::area([Vec3::ZERO, Vec3::X, Vec3::Z])
            .prepare()
            .expect("area");
        assert!(area.occlusion_targets(Vec3::Y, 8).is_empty());
    }

    #[test]
    fn chunk_culling_bounds_the_work() {
        let n = 2000;
        let src = ExtendedSource::line((0..=n).map(|i| Vec3::new(i as f32, 0.0, 0.0)))
            .prepare()
            .expect("line");
        let h = src.hear(Vec3::new(10.0, 0.0, 3.0), 50.0);
        // The nearest search stops after the first chunks; the integral sees only chunks in range.
        assert!(h.segments_tested < 200, "tested {}", h.segments_tested);
        assert!((h.nearest.x - 10.0).abs() < 1e-3);
    }

    #[test]
    fn area_sources_envelop_inside_and_narrow_outside() {
        let field = ExtendedSource::area([
            Vec3::new(-20.0, 0.0, -20.0),
            Vec3::new(20.0, 0.0, -20.0),
            Vec3::new(20.0, 0.0, 20.0),
            Vec3::new(-20.0, 0.0, 20.0),
        ])
        .prepare()
        .expect("area");
        let inside = field.hear(Vec3::new(3.0, 1.7, 2.0), 500.0);
        assert!(inside.inside && inside.spread == 1.0);
        assert!((inside.distance - 1.7).abs() < 1e-4 && (inside.nearest.x - 3.0).abs() < 1e-4);
        let outside = field.hear(Vec3::new(0.0, 1.7, 200.0), 1000.0);
        assert!(!outside.inside && outside.spread < 0.3, "{}", outside.spread);
        assert!((outside.nearest.z - 20.0).abs() < 1e-3);
        // Over a wide field the level stays near a point's at ear height, and is capped.
        assert!(
            inside.gain_db > -6.0 && inside.gain_db <= 18.0,
            "{}",
            inside.gain_db
        );
    }

    #[test]
    fn degenerate_shapes_are_refused() {
        assert!(ExtendedSource::line([Vec3::ZERO]).prepare().is_none());
        assert!(ExtendedSource::area([Vec3::ZERO, Vec3::X]).prepare().is_none());
        assert!(
            ExtendedSource::line([Vec3::ZERO, Vec3::new(f32::NAN, 0.0, 0.0)])
                .prepare()
                .is_none()
        );
        // A zero-length line still answers finitely.
        let dot = ExtendedSource::line([Vec3::ZERO, Vec3::ZERO])
            .prepare()
            .expect("two points");
        let h = dot.hear(Vec3::new(3.0, 0.0, 0.0), 100.0);
        assert!(h.gain_db.is_finite() && h.spread.is_finite());
    }
}
