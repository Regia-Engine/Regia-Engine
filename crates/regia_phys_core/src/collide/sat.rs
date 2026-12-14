// SPDX-License-Identifier: MPL-2.0
//! Separating-axis narrow phase (`collide::sat`) with per-pair separator memoization, per-pass
//! vertex support caching, and position-exact overlap memos.
//!
//! Face normals are always tested in deterministic order (`x.planes`, then `y.planes`). Setting
//! `edge_axes = true` additionally tests non-parallel edge-edge cross-product axes so rotated
//! convex pieces crossing corner-to-corner separate cleanly; setting `edge_axes = false` runs
//! face-normals-only SAT.
//!
//! Every cache type here ([`SeparatorMemo`], [`Supports`], [`OverlapMemo`], [`PairMemo`]) is
//! derived per-pass scratch that never alters results and never enters a snapshot or state hash.

use crate::collide::pair::{sphere_part_with_face_slack, sphere_sphere};
use crate::collide::pool::{Apart, Geom, Skips, WorldPart, balls_meet, reference_point};
use crate::collide::{CollideBody, ColliderShape, CollisionStats, ContactParams};
use crate::float::{det_max, det_min};
use crate::linalg::{Vec3, sqrt};

/// Default maximum number of part-pair separating axes retained per body pair in [`SeparatorMemo`].
pub const DEFAULT_MAX_SEPARATORS: usize = 16;

/// Default maximum number of part pairs whose vertex supports are cached per body pair in
/// [`Supports`].
pub const DEFAULT_MAX_SUPPORT_PAIRS: usize = 64;

/// A previously separating axis between two convex pieces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeparatingAxis {
    /// Face normal index in the first piece (`x.planes[axis]`).
    First(usize),
    /// Face normal index in the second piece (`y.planes[axis]`).
    Second(usize),
    /// Cross-product axis of edge `x.edges[first]` and edge `y.edges[second]` (used only when
    /// `edge_axes` is enabled).
    Edge(usize, usize),
}

/// One cached entry in [`SeparatorMemo`]: part-index pair and its last separating axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Separator {
    /// `(first_part_index, second_part_index)` within the two bodies' part lists.
    pub parts: (usize, usize),
    /// Axis that separated this part pair on the previous test.
    pub axis: SeparatingAxis,
}

/// Bounded ring cache of separating axes for one body pair during a collision pass.
///
/// Re-testing a previously separating axis first proves `None` in one axis check when the pieces
/// remain separated; if the axis no longer separates, the full ordered SAT runs so tie-breaking
/// and output bits are unchanged.
#[derive(Clone, Debug)]
pub struct SeparatorMemo {
    /// Whether caching and lookup are enabled (controlled by [`ContactParams::separator_cache`]).
    pub enabled: bool,
    entries: Vec<Separator>,
    next: usize,
    max_entries: usize,
}

impl Default for SeparatorMemo {
    fn default() -> Self {
        Self::new(false, DEFAULT_MAX_SEPARATORS)
    }
}

impl SeparatorMemo {
    /// Create a separator cache with explicit `enabled` switch and entry cap `max_entries`.
    #[must_use]
    pub fn new(enabled: bool, max_entries: usize) -> Self {
        Self {
            enabled,
            entries: Vec::new(),
            next: 0,
            max_entries,
        }
    }

    /// Create a separator cache with the default capacity ([`DEFAULT_MAX_SEPARATORS`]).
    #[must_use]
    pub fn with_enabled(enabled: bool) -> Self {
        Self::new(enabled, DEFAULT_MAX_SEPARATORS)
    }

    /// Clear all cached entries while keeping the allocated buffer.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.next = 0;
    }

    /// Reset `enabled`, capacity `max_entries`, and clear all entries while retaining capacity.
    pub fn reset(&mut self, enabled: bool, max_entries: usize) {
        self.enabled = enabled;
        self.max_entries = max_entries;
        self.entries.clear();
        self.next = 0;
    }

    /// Currently cached separator entries.
    #[must_use]
    pub fn entries(&self) -> &[Separator] {
        &self.entries
    }

    /// Record `axis` as separating `parts` when enabled and `max_entries > 0`.
    pub fn remember(&mut self, parts: (usize, usize), axis: SeparatingAxis) {
        if !self.enabled || self.max_entries == 0 {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.parts == parts) {
            entry.axis = axis;
        } else if self.entries.len() < self.max_entries {
            self.entries.push(Separator { parts, axis });
        } else {
            self.entries[self.next] = Separator { parts, axis };
            self.next = (self.next + 1) % self.max_entries;
        }
    }
}

/// Per-body-pair cache of minimum vertex projections (`min_v dot(n, v)`) for each face normal of
/// each part pair encountered during a collision pass.
///
/// Orientations stay fixed throughout a pass while positions translate, so vertex supports in body
/// axes remain exact for every repeated test of the same part pair.
/// Clear this cache before changing either geometry, orientation, or part indexing.
#[derive(Clone, Debug)]
pub struct Supports {
    /// `(first_part, second_part, start_offset_in_vals)` for each cached part pair.
    keys: Vec<(usize, usize, usize)>,
    /// Cached minimum projections (`f32::NAN` for uncomputed slots).
    vals: Vec<f32>,
    max_pairs: usize,
}

impl Default for Supports {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SUPPORT_PAIRS)
    }
}

impl Supports {
    /// Create a support cache holding at most `max_pairs` part pairs.
    #[must_use]
    pub fn new(max_pairs: usize) -> Self {
        Self {
            keys: Vec::new(),
            vals: Vec::new(),
            max_pairs,
        }
    }

    /// Clear all cached supports while keeping backing storage.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.vals.clear();
    }

    /// Reset the pair limit and clear all cached supports.
    pub fn reset(&mut self, max_pairs: usize) {
        self.max_pairs = max_pairs;
        self.clear();
    }

    /// Return the mutable support slice (`len` entries, one per face of `x` then one per face of
    /// `y`) for `parts`, or an empty slice once `max_pairs` distinct part pairs are already cached.
    pub fn of(&mut self, parts: (usize, usize), len: usize) -> &mut [f32] {
        let key = parts;
        let start = match self.keys.iter().find(|k| (k.0, k.1) == key) {
            Some(k) => k.2,
            None if self.keys.len() < self.max_pairs => {
                let start = self.vals.len();
                self.keys.push((key.0, key.1, start));
                self.vals.resize(start + len, f32::NAN);
                start
            }
            None => return &mut [],
        };
        &mut self.vals[start..start + len]
    }
}

/// Minimum `dot(n, v)` over `verts`, folded with [`det_min`] from `f32::MAX` (never returns NaN).
#[must_use]
pub fn least(n: Vec3, verts: &[Vec3]) -> f32 {
    verts.iter().map(|v| n.dot(*v)).fold(f32::MAX, det_min)
}

/// Read cached support `sup[k]`, computing and storing `f()` on first use; when `k` is out of
/// range (uncached), computes `f()` directly.
pub fn support(sup: &mut [f32], k: usize, f: impl FnOnce() -> f32) -> f32 {
    match sup.get_mut(k) {
        Some(s) if !s.is_nan() => *s,
        Some(s) => {
            *s = f();
            *s
        }
        None => f(),
    }
}

/// Overlap gap along `x.planes[axis]` against `y` offset by `rel`, scanning `y.verts` directly.
#[must_use]
pub fn first_axis_gap(x: &WorldPart, y: &WorldPart, rel: Vec3, axis: usize) -> f32 {
    let (n, w) = x.planes[axis];
    let base = n.dot(rel);
    let min_y = y.verts.iter().map(|v| base + n.dot(*v)).fold(f32::MAX, det_min);
    w - min_y
}

/// Overlap gap along `x.planes[axis]` using cached vertex support `sup[axis]` when available.
///
/// Because IEEE addition `base + s` is monotone in `s`, `base + min_v dot(n, v)` matches
/// `min_v (base + dot(n, v))` bit for bit whenever `base` is finite and `s < f32::MAX`. Non-finite
/// bases or empty vertex sets fall back to [`first_axis_gap`]. The sum is folded against the
/// same initial `f32::MAX` sentinel, including when a finite addition overflows.
pub fn first_axis_gap_from(x: &WorldPart, y: &WorldPart, rel: Vec3, axis: usize, sup: &mut [f32]) -> f32 {
    if sup.is_empty() {
        return first_axis_gap(x, y, rel, axis);
    }
    let (n, w) = x.planes[axis];
    let base = n.dot(rel);
    let s = support(sup, axis, || least(n, &y.verts));
    if base.is_finite() && s < f32::MAX {
        w - det_min(f32::MAX, base + s)
    } else {
        first_axis_gap(x, y, rel, axis)
    }
}

/// Overlap gap along `y.planes[axis]` using cached vertex support `sup[x.planes.len() + axis]`.
pub fn second_axis_gap_from(x: &WorldPart, y: &WorldPart, rel: Vec3, axis: usize, sup: &mut [f32]) -> f32 {
    let (m, u) = y.planes[axis];
    let max_y = m.dot(rel) + u;
    let min_x = support(sup, x.planes.len() + axis, || least(m, &x.verts));
    max_y - min_x
}

/// Test the cross-product axis of `x.edges[ix_e]` and `y.edges[iy_e]`.
///
/// Returns `None` if either edge index is invalid, an edge has zero length, or the cross product
/// is zero or non-finite. Tiny cross products are recomputed from component-scaled edges to
/// avoid losing separating axes solely because the geometry uses small units.
/// Otherwise returns `Some((gap, dir))` where `gap < 0.0` proves separation and `gap >= 0.0` gives
/// penetration depth along unit `dir` pointing from `x` toward `y`.
fn edge_axis_gap(x: &WorldPart, y: &WorldPart, rel: Vec3, ix_e: usize, iy_e: usize) -> Option<(f32, Vec3)> {
    let ea = *x.edges.get(ix_e)?;
    let eb = *y.edges.get(iy_e)?;
    let (a0, a1) = (*x.verts.get(ea[0] as usize)?, *x.verts.get(ea[1] as usize)?);
    let (b0, b1) = (*y.verts.get(eb[0] as usize)?, *y.verts.get(eb[1] as usize)?);
    let a = a1 - a0;
    let b = b1 - b0;
    let mut raw = a.cross(b);
    let mut len2 = raw.dot(raw);
    if !(len2.is_finite() && len2 > 1e-10) {
        let scaled = |v: Vec3| {
            let scale = det_max(v.x.abs(), det_max(v.y.abs(), v.z.abs()));
            (scale.is_finite() && scale > 0.0).then(|| Vec3::new(v.x / scale, v.y / scale, v.z / scale))
        };
        raw = scaled(a)?.cross(scaled(b)?);
        let scale = det_max(raw.x.abs(), det_max(raw.y.abs(), raw.z.abs()));
        if !(scale.is_finite() && scale > 0.0) {
            return None;
        }
        raw = Vec3::new(raw.x / scale, raw.y / scale, raw.z / scale);
        len2 = raw.dot(raw);
    }
    let inv = 1.0 / sqrt(len2);
    let mut axis = raw.scale(inv);
    let c_diff = (rel + y.centre) - x.centre;
    if axis.dot(c_diff) < 0.0 {
        axis = axis.scale(-1.0);
    }

    let (mut min_x, mut max_x) = (f32::MAX, f32::MIN);
    for &v in &x.verts {
        let p = axis.dot(v);
        min_x = det_min(min_x, p);
        max_x = det_max(max_x, p);
    }
    let base = axis.dot(rel);
    let (mut min_y, mut max_y) = (f32::MAX, f32::MIN);
    for &v in &y.verts {
        let p = base + axis.dot(v);
        min_y = det_min(min_y, p);
        max_y = det_max(max_y, p);
    }
    if min_x > max_x || min_y > max_y {
        return None;
    }
    let gap_xy = max_x - min_y;
    let gap_yx = max_y - min_x;
    if gap_xy < 0.0 || gap_yx < 0.0 {
        return Some((det_min(gap_xy, gap_yx), axis));
    }
    if gap_xy <= gap_yx {
        Some((gap_xy, axis))
    } else {
        Some((gap_yx, axis.scale(-1.0)))
    }
}

/// Separating-axis test between two convex pieces `x` and `y` (`rel = b.position - a.position`)
/// without caching.
///
/// Returns `Some((normal, depth))` with `normal` pointing from `x` toward `y`, or `None` when
/// separated.
#[must_use]
pub fn part_part(x: &WorldPart, y: &WorldPart, rel: Vec3, edge_axes: bool) -> Option<(Vec3, f32)> {
    part_part_memo(
        x,
        y,
        rel,
        (0, 0),
        &mut SeparatorMemo::default(),
        &mut CollisionStats::default(),
        edge_axes,
    )
}

/// Separating-axis test using a [`SeparatorMemo`] (no cached vertex supports).
pub fn part_part_memo(
    x: &WorldPart,
    y: &WorldPart,
    rel: Vec3,
    parts: (usize, usize),
    memo: &mut SeparatorMemo,
    stats: &mut CollisionStats,
    edge_axes: bool,
) -> Option<(Vec3, f32)> {
    part_part_supported((x, y), rel, parts, memo, &mut [], stats, edge_axes)
}

/// Separating-axis test between convex pieces `pair = (x, y)` using both `memo` and cached vertex
/// supports `sup` (pass `&mut []` to disable support caching).
///
/// When `edge_axes` is `false`, only face normals (`x.planes` then `y.planes`) are tested. When
/// `edge_axes` is `true`, non-parallel edge-edge cross-product axes are also tested after faces.
/// Cached supports must belong to these exact geometries and orientations; use a fresh slice or
/// clear the owning [`Supports`] when either changes. Cached separator indices are revalidated.
pub fn part_part_supported(
    pair: (&WorldPart, &WorldPart),
    rel: Vec3,
    parts: (usize, usize),
    memo: &mut SeparatorMemo,
    sup: &mut [f32],
    stats: &mut CollisionStats,
    edge_axes: bool,
) -> Option<(Vec3, f32)> {
    let (x, y) = pair;
    // Volumes and face order stay fixed throughout a pass. A cached axis that still separates
    // proves the same None as the full test; otherwise fall through to the exact ordered loop so
    // tie-breaking and bits are preserved.
    if memo.enabled
        && let Some(entry) = memo.entries.iter().find(|entry| entry.parts == parts)
    {
        match entry.axis {
            SeparatingAxis::First(axis) if axis < x.planes.len() => {
                stats.axis_tests += 1;
                if first_axis_gap_from(x, y, rel, axis, sup) < 0.0 {
                    stats.axis_reused += 1;
                    return None;
                }
            }
            SeparatingAxis::Second(axis) if axis < y.planes.len() => {
                stats.axis_tests += 1;
                if second_axis_gap_from(x, y, rel, axis, sup) < 0.0 {
                    stats.axis_reused += 1;
                    return None;
                }
            }
            SeparatingAxis::Edge(ix_e, iy_e) if edge_axes => {
                stats.axis_tests += 1;
                if let Some((gap, _)) = edge_axis_gap(x, y, rel, ix_e, iy_e)
                    && gap < 0.0
                {
                    stats.axis_reused += 1;
                    return None;
                }
            }
            SeparatingAxis::First(_) | SeparatingAxis::Second(_) | SeparatingAxis::Edge(..) => {}
        }
    }

    let mut best = (f32::MAX, Vec3::ZERO);
    for (axis, &(n, _)) in x.planes.iter().enumerate() {
        stats.axis_tests += 1;
        let o = first_axis_gap_from(x, y, rel, axis, sup);
        if o < 0.0 {
            memo.remember(parts, SeparatingAxis::First(axis));
            return None;
        }
        if o < best.0 {
            best = (o, n);
        }
    }
    for (axis, &(m, _)) in y.planes.iter().enumerate() {
        stats.axis_tests += 1;
        let o = second_axis_gap_from(x, y, rel, axis, sup);
        if o < 0.0 {
            memo.remember(parts, SeparatingAxis::Second(axis));
            return None;
        }
        if o < best.0 {
            best = (o, m.scale(-1.0));
        }
    }
    if edge_axes {
        for ix_e in 0..x.edges.len() {
            for iy_e in 0..y.edges.len() {
                if let Some((o, dir)) = edge_axis_gap(x, y, rel, ix_e, iy_e) {
                    stats.axis_tests += 1;
                    if o < 0.0 {
                        memo.remember(parts, SeparatingAxis::Edge(ix_e, iy_e));
                        return None;
                    }
                    if o < best.0 {
                        best = (o, dir);
                    }
                }
            }
        }
    }
    Some((best.1, best.0))
}

/// Cached result of [`overlap`] keyed by the raw IEEE bits of both body positions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlapMemo {
    /// Raw bits `[a.x, a.y, a.z, b.x, b.y, b.z]` at which `found` was computed.
    pub at: [u32; 6],
    /// Narrow-phase `(normal, depth)` found at `at`.
    pub found: Option<(Vec3, f32)>,
}

/// Per-pair narrow-phase cache holding the last overlap query, separating axes, and vertex
/// supports for one body pair during a collision pass.
#[derive(Clone, Debug, Default)]
pub struct PairMemo {
    /// Position-exact overlap memo for repeated solver passes within a tick.
    pub overlap: Option<OverlapMemo>,
    /// Cached separating axes per part pair.
    pub separators: SeparatorMemo,
    /// Cached vertex supports per part pair.
    pub supports: Supports,
}

impl PairMemo {
    /// Reset the memo for a new pair using `params`, retaining allocated capacities.
    ///
    /// Reset before changing either body's geometry, orientation, motion flag, or shape, before
    /// changing parameters, and before reusing this memo for a different ordered body pair.
    /// Only positions may change between queries without a reset; supports depend on geometry
    /// and the overlap memo keys only positions.
    pub fn reset(&mut self, params: &ContactParams) {
        self.overlap = None;
        self.separators
            .reset(params.separator_cache, params.limits.max_separators);
        self.supports.reset(params.limits.max_support_pairs);
    }
}

/// Pack both body positions as raw IEEE 754 bit patterns for exact cache keying.
#[inline]
#[must_use]
pub fn position_bits(a: Vec3, b: Vec3) -> [u32; 6] {
    [
        a.x.to_bits(),
        a.y.to_bits(),
        a.z.to_bits(),
        b.x.to_bits(),
        b.y.to_bits(),
        b.z.to_bits(),
    ]
}

/// Deepest contact `(normal, depth)` between two bodies' volumes, with unit `normal` pointing from
/// `a` toward `b`.
///
/// `skips = (skip_in_a, skip_in_b)` carries optional world-space reference points (typically a
/// moving body's center); convex pieces of the opposing body that contain that point are skipped.
pub fn narrow<U>(
    a: (&CollideBody<U>, &Geom),
    b: (&CollideBody<U>, &Geom),
    salt: usize,
    skips: (Option<Vec3>, Option<Vec3>),
    params: &ContactParams,
    memo: &mut PairMemo,
    stats: &mut CollisionStats,
) -> Option<(Vec3, f32)> {
    let _span = tracing::trace_span!("collide_narrow", first = a.0.id.index, second = b.0.id.index).entered();
    let (a, ga) = a;
    let (b, gb) = b;
    if a.shape == ColliderShape::None || b.shape == ColliderShape::None {
        return None;
    }
    let (skip_in_a, skip_in_b) = skips;
    let deeper = |best: Option<(Vec3, f32)>, c: Option<(Vec3, f32)>| match (best, c) {
        (Some(x), Some(y)) if y.1 > x.1 => Some(y),
        (None, c) => c,
        (best, _) => best,
    };
    match (ga, gb) {
        (
            Geom::Sphere {
                offset: oa,
                radius: ra,
            },
            Geom::Sphere {
                offset: ob,
                radius: rb,
            },
        ) => sphere_sphere(a.position + *oa, *ra, b.position + *ob, *rb, salt, params.up),
        (Geom::Sphere { offset, radius }, Geom::Parts(parts, _)) => {
            let q = (a.position + *offset) - b.position;
            let mut best = None;
            for p in parts {
                if skip_in_b.is_some_and(|s| p.contains(s - b.position)) {
                    continue;
                }
                let d = q - p.centre;
                let reach = radius + p.radius;
                if d.dot(d) < reach * reach {
                    best = deeper(
                        best,
                        sphere_part_with_face_slack(q, *radius, p, params.sphere_face_slack),
                    );
                }
            }
            best
        }
        (Geom::Parts(..), Geom::Sphere { .. }) => narrow(
            (b, gb),
            (a, ga),
            salt,
            (skip_in_b, skip_in_a),
            params,
            memo,
            stats,
        )
        .map(|(n, d)| (n.scale(-1.0), d)),
        (Geom::Parts(pa, ball_a), Geom::Parts(pb, ball_b)) => {
            let rel = b.position - a.position;
            let apart = Apart::new(*ball_a, *ball_b, rel, Vec3::ZERO);
            if apart.as_ref().is_some_and(Apart::bodies) {
                return None;
            }
            let mut best = None;
            let skip_b = Skips::new(pb, skip_in_b, b.position);
            for (ix, x) in pa.iter().enumerate() {
                if apart.as_ref().is_some_and(|f| f.piece(x)) {
                    continue;
                }
                if skip_in_a.is_some_and(|s| x.contains(s - a.position)) {
                    continue;
                }
                for (iy, y) in pb.iter().enumerate() {
                    if balls_meet(x, y, rel) && !skip_b.has(iy) {
                        let sup = memo.supports.of((ix, iy), x.planes.len() + y.planes.len());
                        let found = part_part_supported(
                            (x, y),
                            rel,
                            (ix, iy),
                            &mut memo.separators,
                            sup,
                            stats,
                            params.edge_axes,
                        );
                        best = deeper(best, found);
                    }
                }
            }
            best
        }
    }
}

/// Deepest overlap between `a` and `b` at their current positions, automatically skipping fixed
/// pieces that already contain a moving body's reference point.
pub fn overlap<U>(
    a: (&CollideBody<U>, &Geom),
    b: (&CollideBody<U>, &Geom),
    salt: usize,
    params: &ContactParams,
    memo: &mut PairMemo,
    stats: &mut CollisionStats,
) -> Option<(Vec3, f32)> {
    let (ba, ga) = a;
    let (bb, gb) = b;
    let inside_b = (ba.moving && !bb.moving).then(|| reference_point(ba, ga));
    let inside_a = (bb.moving && !ba.moving).then(|| reference_point(bb, gb));
    narrow(a, b, salt, (inside_a, inside_b), params, memo, stats)
}

/// Position-memoized [`overlap`] for body pair `(ia, ib)`, updating `stats.narrow_tests` and
/// `stats.narrow_reused`.
pub fn memo_overlap<U>(
    bodies: &[CollideBody<U>],
    geoms: &[Option<Geom>],
    ia: usize,
    ib: usize,
    params: &ContactParams,
    memo: &mut PairMemo,
    stats: &mut CollisionStats,
) -> Option<(Vec3, f32)> {
    let (Some(ga), Some(gb)) = (&geoms[ia], &geoms[ib]) else {
        return None;
    };
    let (a, b) = (&bodies[ia], &bodies[ib]);
    let at = position_bits(a.position, b.position);
    stats.narrow_tests += 1;
    match memo.overlap {
        Some(m) if m.at == at => {
            stats.narrow_reused += 1;
            m.found
        }
        _ => {
            let found = overlap((a, ga), (b, gb), ia + ib, params, memo, stats);
            memo.overlap = Some(OverlapMemo { at, found });
            found
        }
    }
}
