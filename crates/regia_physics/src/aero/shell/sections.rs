// SPDX-License-Identifier: MPL-2.0
//! Groups surface samples that lie on a thin part of the outer shape into sections (ADR-17097).
//!
//! Sections are built directly from each sample's opposite-surface thickness ray (`Sample::through`)
//! rather than from body-axis patch bins. Surface neighbors connect order-independently across
//! smooth thickness gradients (blocking step jumps into thick blocks without slicing tapered wedges
//! into bands). Each connected component takes its mean normal and orientation coherence from its
//! symmetric 3x3 normal tensor, so the partition is invariant under part order, cuts, mirrors,
//! scaling and body rotations. Both `opposed` and thickness-to-width ratio blend smoothly between
//! thin-wing lift and bluff pressure, and solid bridges across bodies interpolate aspect ratio
//! linearly across the bridge band using smooth symmetric root anchors.

use glam::DVec3;

use super::scan::{Body, Sample, Spread};

/// `opposed` below this gets zero wing weight (wedge angle >= ~64°).
const OPPOSED_LOW: f64 = 0.85;
/// `opposed` at or above this gets full wing weight (parallel faces and airfoils up to ~23° taper).
const OPPOSED_HIGH: f64 = 0.98;
/// Least cosine between mid-surface normals of direct surface neighbors.
const ALIGNED: f64 = 0.9;
/// Lower cosine between a sample's mid-surface normal and its section's mean normal.
const ALIGN_LOW: f64 = 0.80;
/// Upper cosine between a sample's mid-surface normal and its section's mean normal.
const ALIGN_HIGH: f64 = 0.92;
/// Lower normal-tensor coherence (`lambda_1 / trace`) where wrapped curved shells fade out.
const COH_LOW: f64 = 0.70;
/// Upper normal-tensor coherence for full thin-section weight.
const COH_HIGH: f64 = 0.85;
/// Most a neighbor's mid surface may rise per meter: the sine of 15 degrees.
const RISE: f64 = 0.258_819_045;
/// Maximum thickness change per meter of mid-surface distance between direct neighbors (~31° taper).
const THICK_SLOPE: f64 = 0.6;
/// Maximum outer-surface step per meter between same-side neighbors before blocking step jumps.
const SURFACE_STEP_SLOPE: f64 = 0.35;
/// Reach between surface neighbors in half lengths of the sample cells.
const REACH: f64 = 1.75;
/// Thickness-to-width ratio at or below which a surface gets full thin-section weight.
const THIN_LOW: f64 = 0.15;
/// Thickness-to-width ratio at or above which a surface gets zero thin-section weight.
const THIN_HIGH: f64 = 0.40;
/// Solid gap over shorter width below which two aligned thin regions merge completely.
const BRIDGE_GAP_LOW: f64 = 1.50;
/// Solid gap over shorter width at or above which bridging fades to zero.
const BRIDGE_GAP_HIGH: f64 = 2.50;
/// Lower normal-alignment cosine for bridging.
const BRIDGE_ANG_LOW: f64 = 0.85;
/// Upper normal-alignment cosine for full bridging.
const BRIDGE_ANG_HIGH: f64 = 0.95;
/// Lower thickness ratio for full bridging.
const BRIDGE_THICK_LOW: f64 = 1.5;
/// Upper thickness ratio where bridging fades to zero.
const BRIDGE_THICK_HIGH: f64 = 3.0;
/// Lower rise-over-allowed ratio for full bridging.
const BRIDGE_RISE_LOW: f64 = 0.75;
/// Upper rise-over-allowed ratio where bridging fades to zero.
const BRIDGE_RISE_HIGH: f64 = 1.25;

/// A thin section found from surface samples.
pub(super) struct Region {
    pub center: DVec3,
    pub normal: DVec3,
    /// One side, m².
    pub area: f64,
    pub extents: [f64; 2],
    pub thickness: f64,
    pub spread: Spread,
}

/// Output of the sample-based section search.
pub(super) struct SectionSet {
    pub regions: Vec<Region>,
    /// Per input sample: section index when thin weight is positive.
    pub sample_section: Vec<Option<u16>>,
    /// Per input sample: continuous thin-section load weight in `0..=1`.
    pub sample_weight: Vec<f64>,
    /// Per input sample: mid-surface normal from `through`, or the sample's own normal.
    pub sample_plane_normal: Vec<DVec3>,
}

/// One sample with positive `w_opp`, in mid-surface coordinates.
struct Candidate {
    sample: usize,
    position: DVec3,
    middle: DVec3,
    normal: DVec3,
    plane_normal: DVec3,
    thickness: f64,
    area: f64,
    spread: Spread,
    w_opp: f64,
    /// Upper bound on half-length in any direction in the sample's plane.
    max_half: f64,
}

/// A working group of candidates before and during bridging.
struct Group {
    members: Vec<usize>,
    center: DVec3,
    normal: DVec3,
    area: f64,
    extents: [f64; 2],
    thickness: f64,
    spread: Spread,
    /// Effective shorter planform width before bridging (not shrunk by an empty fuselage gap).
    width: f64,
    /// Smooth coherence weight from the group's orientation tensor, suppressing wrapped shells.
    w_coh: f64,
    min_bound: DVec3,
    max_bound: DVec3,
}

/// Smooth Hermite step from 0 at `x <= 0` to 1 at `x >= 1`.
fn smooth(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Thinness weight in `0..=1` for thickness-to-width ratio `ratio`.
fn thin_weight(ratio: f64) -> f64 {
    1.0 - smooth((ratio - THIN_LOW) / (THIN_HIGH - THIN_LOW))
}

/// Alignment weight in `0..=1` for the cosine between a sample's normal and its section's normal.
fn align_weight(dot: f64) -> f64 {
    smooth((dot.abs() - ALIGN_LOW) / (ALIGN_HIGH - ALIGN_LOW))
}

/// Effective shorter planform width, guarding against single coarse cells on tiny faces.
fn effective_width(area: f64, extents: [f64; 2]) -> f64 {
    if extents[0] <= 0.0 {
        return 0.0;
    }
    extents[1].min(area / extents[0])
}

/// Half the length of a sample cell along `direction` (unit), from its spread.
fn half_length(candidate: &Candidate, direction: DVec3) -> f64 {
    (3.0 * candidate.spread.product(direction, direction))
        .max(0.0)
        .sqrt()
}

/// Principal lengths of the rectangle with `spread` in the plane perpendicular to `normal`.
fn principal_extents(spread: &Spread, normal: DVec3) -> [f64; 2] {
    let u = normal.any_orthonormal_vector();
    let v = normal.cross(u);
    let (uu, vv, uv) = (spread.product(u, u), spread.product(v, v), spread.product(u, v));
    let (mean, half) = ((uu + vv) * 0.5, (uu - vv) * 0.5);
    let swing = (half * half + uv * uv).sqrt();
    [mean + swing, mean - swing].map(|m| (12.0 * m).max(0.0).sqrt())
}

/// Dominant unit eigenvector and eigenvalue of a symmetric 3x3 PSD matrix `[xx, yy, zz, xy, xz, yz]`
/// via cyclic Jacobi rotations using only `+ - * /` and `sqrt` (no platform libm).
fn dominant_eigenvector(m: [f64; 6]) -> (DVec3, f64) {
    let mut a = [[m[0], m[3], m[4]], [m[3], m[1], m[5]], [m[4], m[5], m[2]]];
    let mut v = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    const PAIRS: [(usize, usize); 3] = [(0, 1), (0, 2), (1, 2)];
    for _ in 0..8 {
        for (p, q) in PAIRS {
            let apq = a[p][q];
            if apq.abs() <= 1e-15 * (a[p][p].abs() + a[q][q].abs()) {
                continue;
            }
            let tau = (a[q][q] - a[p][p]) / (2.0 * apq);
            let t = if tau >= 0.0 {
                1.0 / (tau + (1.0 + tau * tau).sqrt())
            } else {
                -1.0 / (-tau + (1.0 + tau * tau).sqrt())
            };
            let c = 1.0 / (1.0 + t * t).sqrt();
            let s = t * c;
            a[p][p] -= t * apq;
            a[q][q] += t * apq;
            a[p][q] = 0.0;
            a[q][p] = 0.0;
            let r = 3 - p - q;
            let arp = c * a[r][p] - s * a[r][q];
            let arq = s * a[r][p] + c * a[r][q];
            a[r][p] = arp;
            a[p][r] = arp;
            a[r][q] = arq;
            a[q][r] = arq;
            for row in &mut v {
                let vrp = c * row[p] - s * row[q];
                let vrq = s * row[p] + c * row[q];
                row[p] = vrp;
                row[q] = vrq;
            }
        }
    }
    let mut best = 0;
    for k in 1..3 {
        if a[k][k] > a[best][best] {
            best = k;
        }
    }
    let vec = DVec3::new(v[0][best], v[1][best], v[2][best]).normalize_or(DVec3::Y);
    (vec, a[best][best])
}

/// Whether two sample mid surfaces continue each other.
fn continues(a: &Candidate, b: &Candidate) -> bool {
    let offset = b.middle - a.middle;
    let distance = offset.length();
    let rise = offset
        .dot(a.plane_normal)
        .abs()
        .max(offset.dot(b.plane_normal).abs());
    a.plane_normal.dot(b.plane_normal).abs() > ALIGNED
        && rise <= ((a.thickness + b.thickness) * 0.5).max(distance * RISE)
}

/// Whether two candidates are direct surface neighbors on one smooth sheet.
///
/// Allows smooth thickness gradients (wedges, tapered airfoils, chamfered rims) while blocking
/// abrupt thickness or surface steps where a thin wing meets a thick block.
fn are_neighbors(a: &Candidate, b: &Candidate, spacing: f64) -> bool {
    if !continues(a, b) {
        return false;
    }
    let offset = b.middle - a.middle;
    let distance = offset.length();
    let (thin, thick) = (a.thickness.min(b.thickness), a.thickness.max(b.thickness));
    if thick - thin > THICK_SLOPE * distance + 0.5 * thin {
        return false;
    }
    if a.normal.dot(b.normal) > 0.9 {
        let surf = b.position - a.position;
        let step = surf.dot(a.normal).abs().max(surf.dot(b.normal).abs());
        if step > SURFACE_STEP_SLOPE * distance + 0.25 * thin {
            return false;
        }
    }
    let direction = offset.normalize_or_zero();
    let reach = REACH * (half_length(a, direction) + half_length(b, direction)) + 0.25 * thin.min(spacing);
    distance <= reach
}

/// Disjoint sets whose root is always the smallest member, so the result has one order.
pub(super) struct Sets(pub Vec<usize>);

impl Sets {
    pub fn root(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }

    pub fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        self.0[a.max(b)] = a.min(b);
    }

    fn groups(&mut self) -> Vec<Vec<usize>> {
        let mut groups = vec![Vec::new(); self.0.len()];
        for i in 0..self.0.len() {
            let root = self.root(i);
            groups[root].push(i);
        }
        groups.retain(|g| !g.is_empty());
        groups
    }
}

/// Computes group moments from `members`, weighting each sample by `weight(candidate)`.
///
/// The mean normal comes from the dominant eigenvector of the sign-invariant orientation tensor
/// `sum w_i (n_i n_i^T)`, so the normal and coherence never depend on member iteration order.
fn build_group_weighted(
    candidates: &[Candidate],
    members: Vec<usize>,
    weight: impl Fn(&Candidate) -> f64,
    keep_width: Option<f64>,
) -> Option<Group> {
    let (mut total_w, mut center, mut thickness) = (0.0, DVec3::ZERO, 0.0);
    let mut tensor = Spread::default();
    let (mut min_bound, mut max_bound) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
    for &m in &members {
        let c = &candidates[m];
        let w = weight(c);
        if w <= 0.0 {
            continue;
        }
        total_w += w;
        center += c.middle * w;
        thickness += c.thickness * w;
        tensor.add_outer(c.plane_normal, w);
        min_bound = min_bound.min(c.middle);
        max_bound = max_bound.max(c.middle);
    }
    if total_w <= 0.0 {
        return None;
    }
    let trace = tensor.0[0] + tensor.0[1] + tensor.0[2];
    if trace <= 0.0 {
        return None;
    }
    let (normal, lambda1) = dominant_eigenvector(tensor.0);
    let coherence = (lambda1 / trace).clamp(0.0, 1.0);
    let w_coh = smooth((coherence - COH_LOW) / (COH_HIGH - COH_LOW));
    if w_coh <= 0.0 {
        return None;
    }
    center /= total_w;
    let (mut spread, mut projected) = (Spread::default(), 0.0);
    for &m in &members {
        let c = &candidates[m];
        let w = weight(c);
        if w <= 0.0 {
            continue;
        }
        spread.add(&c.spread, w / total_w);
        spread.add_outer(c.middle - center, w / total_w);
        projected += w * c.normal.dot(normal).abs();
    }
    let area = projected * 0.5;
    let extents = principal_extents(&spread, normal);
    let width = keep_width.unwrap_or_else(|| effective_width(area, extents));
    Some(Group {
        members,
        center,
        normal,
        area,
        extents,
        thickness: thickness / total_w,
        spread,
        width,
        w_coh,
        min_bound,
        max_bound,
    })
}

/// Builds a thin group with one thinness- and alignment-reweighting pass so thick ends of a
/// tapered ramp or steeply bent side bevels drop cleanly out of the planform.
fn build_thin_group(candidates: &[Candidate], members: Vec<usize>) -> Option<Group> {
    let mut raw = build_group_weighted(candidates, members, |c| c.area * c.w_opp, None)?;
    if raw.width <= 0.0 {
        return None;
    }
    let width = raw.width;
    let normal = raw.normal;
    raw.members.retain(|&m| {
        let c = &candidates[m];
        thin_weight(c.thickness / width) * align_weight(c.plane_normal.dot(normal)) > 0.0
    });
    if raw.members.is_empty() {
        return None;
    }
    build_group_weighted(
        candidates,
        raw.members,
        |c| c.area * c.w_opp * thin_weight(c.thickness / width) * align_weight(c.plane_normal.dot(normal)),
        None,
    )
}

/// Minimum Euclidean distance from a point to an axis-aligned box.
fn point_to_box(p: DVec3, min: DVec3, max: DVec3) -> f64 {
    let clamped = p.clamp(min, max);
    (p - clamped).length()
}

/// Minimum Euclidean distance between two axis-aligned boxes.
fn box_to_box(min_a: DVec3, max_a: DVec3, min_b: DVec3, max_b: DVec3) -> f64 {
    let gap = (min_a - max_b).max(min_b - max_a).max(DVec3::ZERO);
    gap.length()
}

/// Smooth, symmetric root anchor on `group`'s mean mid-plane, weighting near-edge samples by a
/// smooth ramp on their minimum distance to the opposite group so parallel facing edges never
/// depend on tie-breaking order.
fn symmetric_root_anchor(
    candidates: &[Candidate],
    near: &[usize],
    min_dist_sq: &[f64],
    group: &Group,
    min_dist: f64,
    band: f64,
) -> Option<DVec3> {
    let (mut sum_w, mut centroid) = (0.0, DVec3::ZERO);
    for (&idx, &d_sq) in near.iter().zip(min_dist_sq) {
        let d = d_sq.sqrt();
        let ramp = 1.0 - smooth((d - min_dist) / band);
        if ramp <= 0.0 {
            continue;
        }
        let c = &candidates[idx];
        let w = c.area * c.w_opp * ramp;
        sum_w += w;
        centroid += c.middle * w;
    }
    if sum_w <= 0.0 {
        return None;
    }
    let point = centroid / sum_w;
    Some(point - group.normal * (point - group.center).dot(group.normal))
}

/// Continuous bridge weight in `0..=1` between two thin groups across solid material.
fn bridge_weight(body: &mut Body, candidates: &[Candidate], a: &Group, b: &Group, spacing: f64) -> f64 {
    let ang = a.normal.dot(b.normal).abs();
    let b_ang = smooth((ang - BRIDGE_ANG_LOW) / (BRIDGE_ANG_HIGH - BRIDGE_ANG_LOW));
    if b_ang <= 0.0 {
        return 0.0;
    }
    let (t_min, t_max) = (a.thickness.min(b.thickness), a.thickness.max(b.thickness));
    if t_min <= 0.0 {
        return 0.0;
    }
    let b_thick = 1.0 - smooth((t_max / t_min - BRIDGE_THICK_LOW) / (BRIDGE_THICK_HIGH - BRIDGE_THICK_LOW));
    if b_thick <= 0.0 {
        return 0.0;
    }
    let min_width = a.width.min(b.width);
    if min_width <= 0.0 {
        return 0.0;
    }
    let b_thin = thin_weight(a.thickness / a.width).min(thin_weight(b.thickness / b.width));
    if b_thin <= 0.0 {
        return 0.0;
    }
    let max_dist = BRIDGE_GAP_HIGH * min_width + 4.0 * spacing;
    if box_to_box(a.min_bound, a.max_bound, b.min_bound, b.max_bound) > max_dist {
        return 0.0;
    }
    let near_a: Vec<usize> = a
        .members
        .iter()
        .copied()
        .filter(|&i| point_to_box(candidates[i].middle, b.min_bound, b.max_bound) <= max_dist)
        .collect();
    let near_b: Vec<usize> = b
        .members
        .iter()
        .copied()
        .filter(|&j| point_to_box(candidates[j].middle, a.min_bound, a.max_bound) <= max_dist)
        .collect();
    if near_a.is_empty() || near_b.is_empty() {
        return 0.0;
    }
    let mut min_a = vec![f64::INFINITY; near_a.len()];
    let mut min_b = vec![f64::INFINITY; near_b.len()];
    let mut min_dist_sq = f64::INFINITY;
    for (p, &i) in near_a.iter().enumerate() {
        let mi = candidates[i].middle;
        for (q, &j) in near_b.iter().enumerate() {
            let d_sq = (mi - candidates[j].middle).length_squared();
            if d_sq < min_a[p] {
                min_a[p] = d_sq;
            }
            if d_sq < min_b[q] {
                min_b[q] = d_sq;
            }
            if d_sq < min_dist_sq {
                min_dist_sq = d_sq;
            }
        }
    }
    if !min_dist_sq.is_finite() {
        return 0.0;
    }
    let min_dist = min_dist_sq.sqrt();
    // Exact tie-free cell-adjusted minimum gap across all near-closest pairs.
    let gap_limit_sq = (min_dist + 2.0 * spacing) * (min_dist + 2.0 * spacing);
    let mut gap = min_dist;
    for (p, &i) in near_a.iter().enumerate() {
        if min_a[p] > gap_limit_sq {
            continue;
        }
        let from = &candidates[i];
        for (q, &j) in near_b.iter().enumerate() {
            if min_b[q] > gap_limit_sq {
                continue;
            }
            let to = &candidates[j];
            let offset = to.middle - from.middle;
            let d_sq = offset.length_squared();
            if d_sq > gap_limit_sq {
                continue;
            }
            let distance = d_sq.sqrt();
            let direction = offset.normalize_or_zero();
            let pair_gap = (distance - half_length(from, direction) - half_length(to, direction)).max(0.0);
            if pair_gap < gap {
                gap = pair_gap;
            }
        }
    }
    let b_gap = 1.0 - smooth((gap / min_width - BRIDGE_GAP_LOW) / (BRIDGE_GAP_HIGH - BRIDGE_GAP_LOW));
    if b_gap <= 0.0 {
        return 0.0;
    }
    let band = (0.5 * min_width).max(spacing);
    let Some(ra) = symmetric_root_anchor(candidates, &near_a, &min_a, a, min_dist, band) else {
        return 0.0;
    };
    let Some(rb) = symmetric_root_anchor(candidates, &near_b, &min_b, b, min_dist, band) else {
        return 0.0;
    };
    let offset = rb - ra;
    let rise = offset.dot(a.normal).abs().max(offset.dot(b.normal).abs());
    let allow_rise = ((a.thickness + b.thickness) * 0.5).max(offset.length() * RISE);
    let b_rise = 1.0 - smooth((rise / allow_rise - BRIDGE_RISE_LOW) / (BRIDGE_RISE_HIGH - BRIDGE_RISE_LOW));
    let geom = b_gap * b_ang * b_rise * b_thick * b_thin;
    if geom <= 0.0 {
        return 0.0;
    }
    if body.is_solid_between(ra, rb) { geom } else { 0.0 }
}

/// Finds all direct surface neighbor edges among candidates using a 3D cell grid of size `4 * spacing`
/// as an exact spatial accelerator for the symmetric Euclidean predicate [`are_neighbors`].
fn collect_edges(candidates: &[Candidate], min: DVec3, spacing: f64) -> Vec<(usize, usize)> {
    // 4 * spacing exceeds REACH * (hl_a + hl_b) + 0.25 * spacing for every lattice and face sample.
    let cell = 4.0 * spacing;
    let large_limit = (0.5 * (cell - 0.25 * spacing) / REACH).max(0.0);
    let mut grid: Vec<([i32; 3], u32)> = Vec::with_capacity(candidates.len());
    let mut large: Vec<usize> = Vec::new();
    for (idx, c) in candidates.iter().enumerate() {
        if c.max_half > large_limit {
            large.push(idx);
        } else {
            let key = [0, 1, 2].map(|a| ((c.middle[a] - min[a]) / cell).floor() as i32);
            grid.push((key, idx as u32));
        }
    }
    grid.sort_unstable();
    let mut cells: Vec<([i32; 3], usize, usize)> = Vec::new();
    let mut start = 0;
    while start < grid.len() {
        let key = grid[start].0;
        let mut end = start + 1;
        while end < grid.len() && grid[end].0 == key {
            end += 1;
        }
        cells.push((key, start, end));
        start = end;
    }
    // The 13 forward half-cube offsets so every adjacent cell pair is visited once.
    const FORWARD: [[i32; 3]; 13] = [
        [0, 0, 1],
        [0, 1, -1],
        [0, 1, 0],
        [0, 1, 1],
        [1, -1, -1],
        [1, -1, 0],
        [1, -1, 1],
        [1, 0, -1],
        [1, 0, 0],
        [1, 0, 1],
        [1, 1, -1],
        [1, 1, 0],
        [1, 1, 1],
    ];
    let mut edges: Vec<(usize, usize)> = Vec::new();
    let mut push_if = |i: usize, j: usize| {
        if are_neighbors(&candidates[i], &candidates[j], spacing) {
            edges.push((i.min(j), i.max(j)));
        }
    };
    for &(key, c_start, c_end) in &cells {
        for (offset, &(_, i_u32)) in grid[c_start..c_end].iter().enumerate() {
            let i = i_u32 as usize;
            for &(_, j_u32) in &grid[c_start + offset + 1..c_end] {
                push_if(i, j_u32 as usize);
            }
        }
        for delta in FORWARD {
            let neighbor = [key[0] + delta[0], key[1] + delta[1], key[2] + delta[2]];
            if let Ok(pos) = cells.binary_search_by_key(&neighbor, |entry| entry.0) {
                let (_, n_start, n_end) = cells[pos];
                for &(_, i_u32) in &grid[c_start..c_end] {
                    let i = i_u32 as usize;
                    for &(_, j_u32) in &grid[n_start..n_end] {
                        push_if(i, j_u32 as usize);
                    }
                }
            }
        }
    }
    for (pos, &i) in large.iter().enumerate() {
        for &(_, j_u32) in &grid {
            push_if(i, j_u32 as usize);
        }
        for &j in &large[pos + 1..] {
            push_if(i, j);
        }
    }
    edges
}

/// Blends `group` smoothly toward the parallel-axis union with its partially bridged partners so
/// that effective aspect ratio interpolates linearly in the peak bridge weight without overshoot.
fn blended_geometry(
    groups: &[Group],
    bridges: &[Vec<f64>],
    i: usize,
) -> (DVec3, DVec3, f64, Spread, [f64; 2]) {
    let group = &groups[i];
    let b_max = bridges[i]
        .iter()
        .enumerate()
        .filter(|&(j, _)| j != i)
        .map(|(_, &b)| b)
        .fold(0.0_f64, f64::max);
    if b_max <= 0.0 {
        return (
            group.center,
            group.normal,
            group.area,
            group.spread,
            group.extents,
        );
    }
    // Full union geometry weighted by relative partner bridge share (strongest partner at 1.0).
    let mut union_area = group.area;
    let mut union_center = group.center * group.area;
    let mut union_normal = group.normal * group.area;
    for (j, other) in groups.iter().enumerate() {
        if i == j || bridges[i][j] <= 0.0 {
            continue;
        }
        let rel = bridges[i][j] / b_max;
        let w = rel * other.area;
        let side = if other.normal.dot(group.normal) < 0.0 {
            -1.0
        } else {
            1.0
        };
        union_area += w;
        union_center += other.center * w;
        union_normal += other.normal * (side * w);
    }
    union_center /= union_area;
    let union_normal = union_normal.normalize_or(group.normal);
    let mut union_spread = Spread::default();
    let self_share = group.area / union_area;
    union_spread.add(&group.spread, self_share);
    union_spread.add_outer(group.center - union_center, self_share);
    for (j, other) in groups.iter().enumerate() {
        if i == j || bridges[i][j] <= 0.0 {
            continue;
        }
        let share = (bridges[i][j] / b_max) * other.area / union_area;
        union_spread.add(&other.spread, share);
        union_spread.add_outer(other.center - union_center, share);
    }
    // Choosing alpha = b * A_i / ((1 - b) * A_u + b * A_i) makes S(b) / A(b) = (1 - b) * AR_i + b * AR_u.
    let alpha = b_max * group.area / ((1.0 - b_max) * union_area + b_max * group.area);
    let area = (1.0 - alpha) * group.area + alpha * union_area;
    let center = group.center * (1.0 - alpha) + union_center * alpha;
    let normal = (group.normal * (1.0 - alpha) + union_normal * alpha).normalize_or(group.normal);
    let mut spread = Spread::default();
    spread.add(&group.spread, 1.0 - alpha);
    spread.add(&union_spread, alpha);
    let extents = principal_extents(&spread, normal);
    (center, normal, area, spread, extents)
}

/// Finds thin sections directly from measured surface samples.
pub(super) fn find(body: &mut Body, samples: &[Sample], min: DVec3, spacing: f64) -> SectionSet {
    let mut sample_plane_normal: Vec<DVec3> = samples.iter().map(|s| s.normal).collect();
    let mut candidates: Vec<Candidate> = Vec::new();
    for (index, sample) in samples.iter().enumerate() {
        let Some((depth, opposite)) = sample.through else {
            continue;
        };
        if depth <= 0.0 || sample.area <= 0.0 {
            continue;
        }
        let between = (sample.normal - opposite) * 0.5;
        let opposed = between.length();
        let plane_normal = between.normalize_or(sample.normal);
        sample_plane_normal[index] = plane_normal;
        let w_opp = smooth((opposed - OPPOSED_LOW) / (OPPOSED_HIGH - OPPOSED_LOW));
        if w_opp <= 0.0 {
            continue;
        }
        let trace = sample.spread.0[0] + sample.spread.0[1] + sample.spread.0[2];
        candidates.push(Candidate {
            sample: index,
            position: sample.position,
            middle: sample.position - sample.normal * (depth * 0.5),
            normal: sample.normal,
            plane_normal,
            thickness: depth,
            area: sample.area,
            spread: sample.spread,
            w_opp,
            max_half: (3.0 * trace).max(0.0).sqrt(),
        });
    }
    let count = candidates.len();
    let mut sample_section = vec![None; samples.len()];
    let mut sample_weight = vec![0.0; samples.len()];
    if count == 0 || spacing <= 0.0 {
        return SectionSet {
            regions: Vec::new(),
            sample_section,
            sample_weight,
            sample_plane_normal,
        };
    }

    // Order-independent connected components: mirrors, cuts and scales always form the same sheets.
    let edges = collect_edges(&candidates, min, spacing);
    let mut sets = Sets((0..count).collect());
    for &(i, j) in &edges {
        sets.join(i, j);
    }

    let mut groups: Vec<Group> = sets
        .groups()
        .into_iter()
        .filter_map(|members| build_thin_group(&candidates, members))
        .collect();

    // Compute bridge weights once; merge any pairs whose bridge weight is saturated (1.0), such as
    // wing halves across a fuselage, then recompute bridges only if a merge happened.
    let n = groups.len();
    let mut bridges = vec![vec![0.0_f64; n]; n];
    let mut hard = Sets((0..n).collect());
    let mut full_merged = false;
    for i in 0..n {
        for j in i + 1..n {
            let b = bridge_weight(body, &candidates, &groups[i], &groups[j], spacing);
            bridges[i][j] = b;
            bridges[j][i] = b;
            if b >= 1.0 - 1e-6 {
                hard.join(i, j);
                full_merged = true;
            }
        }
    }
    if full_merged {
        groups = hard
            .groups()
            .into_iter()
            .filter_map(|group| {
                let kept_width = group.iter().map(|&g| groups[g].width).fold(0.0_f64, f64::max);
                let mut members: Vec<usize> = group
                    .iter()
                    .flat_map(|&g| std::mem::take(&mut groups[g].members))
                    .collect();
                members.sort_unstable();
                let raw = build_group_weighted(&candidates, members, |c| c.area * c.w_opp, None)?;
                let width = raw.width.max(kept_width);
                let normal = raw.normal;
                build_group_weighted(
                    &candidates,
                    raw.members,
                    |c| {
                        c.area
                            * c.w_opp
                            * thin_weight(c.thickness / width)
                            * align_weight(c.plane_normal.dot(normal))
                    },
                    Some(width),
                )
            })
            .collect();
        groups.sort_by_key(|g| candidates[g.members[0]].sample);
        let m = groups.len();
        bridges = vec![vec![0.0_f64; m]; m];
        for i in 0..m {
            for j in i + 1..m {
                let b = bridge_weight(body, &candidates, &groups[i], &groups[j], spacing);
                bridges[i][j] = b;
                bridges[j][i] = b;
            }
        }
    }

    let mut regions: Vec<Region> = Vec::with_capacity(groups.len());
    for (i, group) in groups.iter().enumerate() {
        let (center, normal, area, spread, extents) = blended_geometry(&groups, &bridges, i);
        let width = group.width.max(effective_width(area, extents));
        if width <= 0.0 || group.w_coh <= 0.0 {
            continue;
        }
        let sec_index = regions.len() as u16;
        let mut any_active = false;
        for &member in &group.members {
            let c = &candidates[member];
            let w = c.w_opp
                * thin_weight(c.thickness / width)
                * align_weight(c.plane_normal.dot(normal))
                * group.w_coh;
            if w > 0.0 {
                sample_section[c.sample] = Some(sec_index);
                sample_weight[c.sample] = w;
                any_active = true;
            }
        }
        if any_active {
            regions.push(Region {
                center,
                normal,
                area,
                extents,
                thickness: group.thickness,
                spread,
            });
        }
    }

    SectionSet {
        regions,
        sample_section,
        sample_weight,
        sample_plane_normal,
    }
}
