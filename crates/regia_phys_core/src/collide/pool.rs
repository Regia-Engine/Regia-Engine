// SPDX-License-Identifier: MPL-2.0
//! World-space convex piece geometry, bounding-ball culling, swept segment-plane tests, and
//! cross-tick volume pooling (`GeomPool`).
//!
//! Every structure in this module is derived scratch rebuilt from body poses and static
//! [`CollisionModel`] data; nothing here enters a [`crate::Snapshot`] or [`crate::StateHash`].

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::arena::EntityId;
use crate::collide::pair::closest_on_segment;
use crate::collide::sat::PairMemo;
use crate::collide::shape::{Basis3, ColliderShape, rotate};
use crate::collide::{CollideBody, CollisionStats};
use crate::float::{det_clamp_f64, det_max, det_max_f64, det_min, det_min_f64};
use crate::geom::CollisionModel;
use crate::linalg::{Vec3, sqrt};
use crate::{DetMath, PinnedLibm};

/// One convex hull piece transformed into world axes, relative to its owning body's position.
///
/// Pair tests require a closed convex volume with finite vertices, outward unit plane normals,
/// valid edge indices, and a conservative nonnegative bounding radius.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldPart {
    /// Vertices relative to the body's position, in world axes.
    pub verts: Vec<Vec3>,
    /// Outward unit normals and offsets: a point `q` relative to the body is inside when
    /// `n · q <= w` for every plane.
    pub planes: Vec<(Vec3, f32)>,
    /// Unique non-coplanar edges as vertex index pairs.
    pub edges: Vec<[u16; 2]>,
    /// Bounding sphere center relative to the body's position.
    pub centre: Vec3,
    /// Bounding sphere radius.
    pub radius: f32,
}

impl WorldPart {
    /// Whether `q` (relative to the body's position) lies inside or on every face plane.
    #[must_use]
    pub fn contains(&self, q: Vec3) -> bool {
        self.planes.iter().all(|&(n, w)| n.dot(q) <= w)
    }
}

/// Lazily evaluated membership mask recording which pieces of a body contain a reference point
/// (`skip_in_*`), so each piece is tested at most once across all parts of the opposing body.
///
/// The first 64 pieces are memoized in two `u64` bitsets; pieces at index 64 and above are queried
/// directly. `contains` is pure, so results match querying on every pair.
pub struct Skips<'a> {
    parts: &'a [WorldPart],
    /// The reference point relative to the body's position, if any.
    at: Option<Vec3>,
    /// Bitset of which of the first 64 pieces have been queried.
    asked: Cell<u64>,
    /// Bitset of which of the first 64 pieces hold the point.
    bits: Cell<u64>,
}

impl<'a> Skips<'a> {
    /// Prepare skip checks for `parts` owned by a body at `position` against optional world-space
    /// `point`.
    #[must_use]
    pub fn new(parts: &'a [WorldPart], point: Option<Vec3>, position: Vec3) -> Self {
        let at = point.map(|s| s - position);
        Self {
            parts,
            at,
            asked: Cell::new(0),
            bits: Cell::new(0),
        }
    }

    /// Whether piece `i` contains the reference point.
    #[must_use]
    pub fn has(&self, i: usize) -> bool {
        let Some(q) = self.at else {
            return false;
        };
        if i >= 64 {
            return self.parts[i].contains(q);
        }
        let bit = 1u64 << i;
        if self.asked.get() & bit == 0 {
            self.asked.set(self.asked.get() | bit);
            if self.parts[i].contains(q) {
                self.bits.set(self.bits.get() | bit);
            }
        }
        self.bits.get() & bit != 0
    }
}

/// Narrow-phase collision volume of a body, in world axes relative to its position.
#[derive(Clone, Debug)]
pub enum Geom {
    /// A sphere centered at `position + offset`.
    Sphere {
        /// Offset from the body's position.
        offset: Vec3,
        /// Sphere radius.
        radius: f32,
    },
    /// Convex pieces together with an `f64` enclosing [`Ball`] around all piece bounding spheres.
    Parts(Vec<WorldPart>, Ball),
}

impl Geom {
    /// Wrap `list` of convex pieces together with their enclosing [`Ball`].
    #[must_use]
    pub fn parts(list: Vec<WorldPart>) -> Self {
        let ball = Ball::of(&list);
        Self::Parts(list, ball)
    }
}

/// Whether the bounding spheres of pieces `x` and `y` (`y`'s body offset by `rel` from `x`'s)
/// strictly overlap: the narrow phase tests the pair only then.
#[inline]
#[must_use]
pub fn balls_meet(x: &WorldPart, y: &WorldPart, rel: Vec3) -> bool {
    let d = (rel + y.centre) - x.centre;
    let reach = x.radius + y.radius;
    d.dot(d) < reach * reach
}

/// Whether the bounding spheres of pieces `x` and `y` touch or overlap while `y`'s body sweeps
/// from `rel` to `rel + d`.
#[inline]
#[must_use]
pub fn balls_meet_along(x: &WorldPart, y: &WorldPart, rel: Vec3, d: Vec3) -> bool {
    let centres = (rel + y.centre) - x.centre;
    let nearest = closest_on_segment(Vec3::ZERO, centres, centres + d);
    let reach = x.radius + y.radius;
    nearest.dot(nearest) <= reach * reach
}

/// Widen an `f32` [`Vec3`] to `[f64; 3]`.
#[inline]
#[must_use]
pub fn wide(v: Vec3) -> [f64; 3] {
    [f64::from(v.x), f64::from(v.y), f64::from(v.z)]
}

/// Euclidean length of an `f64` 3-vector using the correctly rounded IEEE square root.
#[inline]
#[must_use]
pub fn wide_len(v: [f64; 3]) -> f64 {
    DetMath::sqrt_f64(&PinnedLibm, v[0] * v[0] + v[1] * v[1] + v[2] * v[2])
}

/// An `f64` bounding ball (relative to its owning body's position) enclosing every piece's
/// bounding sphere, used by [`Apart`] to cull non-overlapping piece pairs conservatively.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ball {
    /// Ball center in `f64`.
    pub centre: [f64; 3],
    /// Ball radius in `f64`, or `f64::INFINITY` when any input piece has non-finite coordinates or
    /// a negative radius (in which case nothing is culled).
    pub radius: f64,
}

impl Ball {
    /// Unbounded sentinel ball that passes over nothing.
    pub const ANY: Self = Self {
        centre: [0.0; 3],
        radius: f64::INFINITY,
    };

    /// Build a conservative enclosing ball around all piece bounding spheres in `parts`.
    #[must_use]
    pub fn of(parts: &[WorldPart]) -> Self {
        let fine = |p: &WorldPart| {
            [p.centre.x, p.centre.y, p.centre.z].iter().all(|v| v.is_finite())
                && p.radius.is_finite()
                && p.radius >= 0.0
        };
        if parts.is_empty() || !parts.iter().all(fine) {
            return Self::ANY;
        }
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in parts {
            let c = wide(p.centre);
            for k in 0..3 {
                lo[k] = det_min_f64(lo[k], c[k]);
                hi[k] = det_max_f64(hi[k], c[k]);
            }
        }
        let centre = [0, 1, 2].map(|k| 0.5 * (lo[k] + hi[k]));
        let mut radius = 0.0f64;
        for p in parts {
            let c = wide(p.centre);
            let off = [c[0] - centre[0], c[1] - centre[1], c[2] - centre[2]];
            radius = det_max_f64(radius, wide_len(off) + f64::from(p.radius));
        }
        Self {
            centre,
            radius: radius * (1.0 + 1e-9),
        }
    }
}

/// Conservative `f64` bounding-ball culler for piece pairs between two multi-part bodies.
///
/// Adds a margin of `1e-3` times the coordinate and radius scale so `f32` rounding in
/// [`balls_meet`] / [`balls_meet_along`] can never disagree with a cull decision: any pair passed
/// over here is guaranteed to fail the exact `f32` piece-ball test.
#[derive(Clone, Copy, Debug)]
pub struct Apart {
    /// `rel` plus the second ball's center, in `f64`.
    to_b: [f64; 3],
    d: [f64; 3],
    a: Ball,
    b: Ball,
    margin: f64,
}

impl Apart {
    /// Prepare a culler for body balls `a` and `b` at body offset `rel` (`b.position - a.position`)
    /// swept by `d`; returns `None` when any value is non-finite.
    #[must_use]
    pub fn new(a: Ball, b: Ball, rel: Vec3, d: Vec3) -> Option<Self> {
        let (r, d) = (wide(rel), wide(d));
        let to_b = [r[0] + b.centre[0], r[1] + b.centre[1], r[2] + b.centre[2]];
        let margin = 1e-3
            * (1.0
                + wide_len(r)
                + wide_len(a.centre)
                + wide_len(b.centre)
                + 2.0 * (a.radius + b.radius)
                + wide_len(d));
        let all = to_b.iter().chain(&d).all(|v| v.is_finite());
        (all && margin.is_finite()).then_some(Self {
            to_b,
            d,
            a,
            b,
            margin,
        })
    }

    /// Whether a sphere of radius `r` at `centre` (relative to the first body) misses the second
    /// ball by more than the conservative margin all along the sweep.
    #[must_use]
    pub fn misses(&self, centre: [f64; 3], r: f64) -> bool {
        let e = [
            self.to_b[0] - centre[0],
            self.to_b[1] - centre[1],
            self.to_b[2] - centre[2],
        ];
        let d = self.d;
        let dd = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
        let t = if dd > 0.0 {
            det_clamp_f64(-(e[0] * d[0] + e[1] * d[1] + e[2] * d[2]) / dd, 0.0, 1.0)
        } else {
            0.0
        };
        let nearest = [e[0] + d[0] * t, e[1] + d[1] * t, e[2] + d[2] * t];
        wide_len(nearest) > r + self.b.radius + self.margin
    }

    /// Whether no piece of the first body can meet any piece of the second.
    #[must_use]
    pub fn bodies(&self) -> bool {
        self.misses(self.a.centre, self.a.radius)
    }

    /// Whether piece `x` of the first body cannot meet any piece of the second.
    #[must_use]
    pub fn piece(&self, x: &WorldPart) -> bool {
        self.misses(wide(x.centre), f64::from(x.radius))
    }
}

/// First parameter `t` in `[0, 1]` where a sphere of radius `pad` swept along `p0 + t * d` enters
/// the convex `part` (whose planes are in world axes relative to `position`), or `None` if it
/// misses.
///
/// The part is expanded along each face normal by `pad`, which is exact on faces and slightly
/// conservative on edges. A segment starting inside returns `Some(0.0)`.
#[must_use]
pub fn segment_part(p0: Vec3, d: Vec3, position: Vec3, part: &WorldPart, pad: f32) -> Option<f32> {
    segment_planes(p0, d, position, part.planes.iter().copied(), pad)
}

/// [`segment_part`] over an iterator of `(normal, offset)` planes, avoiding intermediate plane
/// allocation when transforming planes on the fly.
#[must_use]
pub fn segment_planes(
    p0: Vec3,
    d: Vec3,
    position: Vec3,
    planes: impl Iterator<Item = (Vec3, f32)>,
    pad: f32,
) -> Option<f32> {
    let start = p0 - position;
    let (mut enter, mut exit) = (0.0f32, 1.0f32);
    for (n, w) in planes {
        let gap = w + pad - n.dot(start);
        let rate = n.dot(d);
        if rate == 0.0 {
            if gap < 0.0 {
                return None;
            }
            continue;
        }
        let t = gap / rate;
        if rate < 0.0 {
            enter = det_max(enter, t);
        } else {
            exit = det_min(exit, t);
        }
        if enter > exit {
            return None;
        }
    }
    Some(enter)
}

/// Cached world-space hull pieces from the previous tick. Because [`world_parts`] depends only on
/// the model and the exact orientation bits, the same `Arc<CollisionModel>` at bit-identical
/// orientation reuses these pieces with zero bit difference.
struct KeptHull {
    model: Arc<CollisionModel>,
    turn: [u32; 9],
    parts: Option<Vec<WorldPart>>,
}

fn turn_bits(r: &Basis3) -> [u32; 9] {
    let [x, y, z] = [r.right, r.up, r.front];
    [x.x, x.y, x.z, y.x, y.y, y.z, z.x, z.y, z.z].map(f32::to_bits)
}

/// Reusable narrow-phase volume pool and cross-tick hull cache.
///
/// Every buffer is cleared before reuse, so pass outputs never depend on pool state. Derived
/// scratch only: cloning starts empty and nothing in this pool belongs in a snapshot or state hash.
#[derive(Default)]
pub struct GeomPool {
    parts: Vec<WorldPart>,
    lists: Vec<Vec<WorldPart>>,
    slots: Vec<Option<Geom>>,
    memos: Vec<PairMemo>,
    /// Previous tick's world-space hull pieces, keyed by entity handle.
    kept: BTreeMap<EntityId, KeptHull>,
    /// Current tick's hull pieces: `(slot, id, model, orientation bits)`.
    hulls: Vec<(usize, EntityId, Arc<CollisionModel>, [u32; 9])>,
}

impl Clone for GeomPool {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for GeomPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GeomPool({} parts, {} memos)",
            self.parts.len(),
            self.memos.len()
        )
    }
}

impl GeomPool {
    /// An empty pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrow a cleared [`WorldPart`] from the pool (reusing prior vector capacities).
    pub fn part(&mut self) -> WorldPart {
        let mut p = self.parts.pop().unwrap_or(WorldPart {
            verts: Vec::new(),
            planes: Vec::new(),
            edges: Vec::new(),
            centre: Vec3::ZERO,
            radius: 0.0,
        });
        p.verts.clear();
        p.planes.clear();
        p.edges.clear();
        p
    }

    /// Borrow an empty `Vec<WorldPart>` from the pool.
    pub fn list(&mut self) -> Vec<WorldPart> {
        let mut l = self.lists.pop().unwrap_or_default();
        l.clear();
        l
    }

    /// Borrow the per-body geometry slot buffer, cleared and sized to `count` `None` entries, and
    /// clear the current tick's hull-tracking list.
    pub fn take_slots(&mut self, count: usize) -> Vec<Option<Geom>> {
        let mut geoms = std::mem::take(&mut self.slots);
        geoms.clear();
        geoms.resize_with(count, || None);
        self.hulls.clear();
        geoms
    }

    /// Return the slot buffer taken by [`Self::take_slots`] after [`Self::recycle`].
    pub fn put_slots(&mut self, slots: Vec<Option<Geom>>) {
        self.slots = slots;
    }

    /// Borrow the reusable pair-memo vector.
    pub fn take_memos(&mut self) -> Vec<PairMemo> {
        std::mem::take(&mut self.memos)
    }

    /// Return the pair-memo vector taken by [`Self::take_memos`].
    pub fn put_memos(&mut self, memos: Vec<PairMemo>) {
        self.memos = memos;
    }

    /// World-space hull pieces for body `id` with `model` rotated by `rotation` in `slot`: reuses
    /// the previous tick's pieces when the same `Arc<CollisionModel>` has bit-identical orientation,
    /// otherwise transforms `model` fresh.
    pub fn hull(
        &mut self,
        slot: usize,
        id: EntityId,
        model: &Arc<CollisionModel>,
        rotation: &Basis3,
        stats: &mut CollisionStats,
    ) -> Vec<WorldPart> {
        let turn = turn_bits(rotation);
        stats.hulls += 1;
        let previous = self.kept.get_mut(&id).and_then(|k| {
            k.parts
                .take()
                .map(|parts| (Arc::ptr_eq(&k.model, model) && k.turn == turn, parts))
        });
        let parts = match previous {
            Some((true, parts)) => {
                stats.hulls_kept += 1;
                parts
            }
            Some((false, parts)) => {
                self.give_back(parts);
                world_parts(model, rotation, self)
            }
            None => world_parts(model, rotation, self),
        };
        self.hulls.push((slot, id, Arc::clone(model), turn));
        parts
    }

    /// Return a `Vec<WorldPart>` and all its parts to the pool for reuse.
    pub fn give_back(&mut self, mut list: Vec<WorldPart>) {
        self.parts.append(&mut list);
        self.lists.push(list);
    }

    /// Reclaim a tick's `geoms`, keeping this tick's hulls for the next tick and returning all
    /// older or non-hull pieces to the pool.
    pub fn recycle(&mut self, geoms: &mut Vec<Option<Geom>>) {
        let _span = tracing::trace_span!("collide_recycle", bodies = geoms.len()).entered();
        let mut kept = std::mem::take(&mut self.kept);
        kept.retain(|_, k| {
            if let Some(parts) = k.parts.take() {
                self.give_back(parts);
                false
            } else {
                true
            }
        });
        for (slot, id, model, turn) in self.hulls.drain(..) {
            if let Some(Some(Geom::Parts(parts, _))) = geoms.get_mut(slot).map(Option::take) {
                kept.insert(
                    id,
                    KeptHull {
                        model,
                        turn,
                        parts: Some(parts),
                    },
                );
            }
        }
        kept.retain(|_, k| k.parts.is_some());
        self.kept = kept;
        for g in geoms.drain(..) {
            if let Some(Geom::Parts(list, _)) = g {
                self.give_back(list);
            }
        }
    }
}

/// Transform every part of `model` into world axes for `rotation`, reusing buffers from `pool`.
pub fn world_parts(model: &CollisionModel, rotation: &Basis3, pool: &mut GeomPool) -> Vec<WorldPart> {
    let _span = tracing::trace_span!("collide_world_parts", parts = model.parts.len()).entered();
    let mut list = pool.list();
    for p in &model.parts {
        let mut w = pool.part();
        w.verts.extend(p.vertices.iter().map(|v| rotate(rotation, *v)));
        w.planes.extend(
            p.planes
                .iter()
                .map(|q| (rotate(rotation, [q[0], q[1], q[2]]), q[3])),
        );
        w.edges.extend_from_slice(&p.edges);
        w.centre = rotate(rotation, p.centre);
        w.radius = p.radius;
        list.push(w);
    }
    list
}

/// Build a single convex [`WorldPart`] for an oriented box (`centre` and `half` extents in the
/// body's frame).
#[must_use]
pub fn box_part(rotation: &Basis3, centre: [f32; 3], half: [f32; 3]) -> WorldPart {
    box_part_in(rotation, centre, half, &mut GeomPool::default())
}

/// Build an oriented box [`WorldPart`] using pooled storage from `pool`.
pub fn box_part_in(rotation: &Basis3, centre: [f32; 3], half: [f32; 3], pool: &mut GeomPool) -> WorldPart {
    let mut part = pool.part();
    let verts = &mut part.verts;
    for sx in [-1.0f32, 1.0] {
        for sy in [-1.0f32, 1.0] {
            for sz in [-1.0f32, 1.0] {
                let v = [
                    centre[0] + sx * half[0],
                    centre[1] + sy * half[1],
                    centre[2] + sz * half[2],
                ];
                verts.push(rotate(rotation, v));
            }
        }
    }
    let axes = [rotation.right, rotation.up, rotation.front];
    let c = rotate(rotation, centre);
    let planes = &mut part.planes;
    for (k, axis) in axes.iter().enumerate() {
        planes.push((*axis, axis.dot(c) + half[k]));
        let neg = axis.scale(-1.0);
        planes.push((neg, neg.dot(c) + half[k]));
    }
    // Vertex index bits: x = 4, y = 2, z = 1; an edge connects indices differing in one bit.
    let edges = &mut part.edges;
    for a in 0u16..8 {
        for bit in [4u16, 2, 1] {
            if a & bit == 0 {
                edges.push([a, a | bit]);
            }
        }
    }
    part.centre = c;
    part.radius = sqrt(half[0] * half[0] + half[1] * half[1] + half[2] * half[2]);
    part
}

/// Build the narrow-phase [`Geom`] for `body`, using `hull` when `body.shape` is
/// [`ColliderShape::Hull`] and falling back to its bounding sphere when `hull` is `None`.
pub fn geom_of<U>(body: &CollideBody<U>, hull: Option<&CollisionModel>, pool: &mut GeomPool) -> Geom {
    match (body.shape, hull) {
        (ColliderShape::Hull { .. }, Some(model)) => Geom::parts(world_parts(model, &body.rotation, pool)),
        (ColliderShape::Hull { centre, radius, .. }, None) => Geom::Sphere {
            offset: rotate(&body.rotation, centre),
            radius,
        },
        (ColliderShape::Box { centre, half }, _) => {
            let mut list = pool.list();
            list.push(box_part_in(&body.rotation, centre, half, pool));
            Geom::parts(list)
        }
        (ColliderShape::Sphere { radius }, _) => Geom::Sphere {
            offset: Vec3::ZERO,
            radius,
        },
        (ColliderShape::None, _) => Geom::Sphere {
            offset: Vec3::ZERO,
            radius: 0.0,
        },
    }
}

/// Reference point used to detect whether a moving body starts inside a fixed body's piece: the
/// sphere center for spheres or the hull bounding-sphere center for multi-part hulls.
#[must_use]
pub fn reference_point<U>(body: &CollideBody<U>, geom: &Geom) -> Vec3 {
    match (geom, body.shape) {
        (Geom::Sphere { offset, .. }, _) => body.position + *offset,
        (Geom::Parts(..), ColliderShape::Hull { centre, .. }) => {
            body.position + rotate(&body.rotation, centre)
        }
        (Geom::Parts(..), _) => body.position,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{ConvexPart, HullParams};

    #[test]
    fn hull_tracking_retains_capacity_after_recycling() {
        let points: Vec<[f32; 3]> = [-1.0, 1.0]
            .into_iter()
            .flat_map(|x| {
                [-1.0, 1.0]
                    .into_iter()
                    .flat_map(move |y| [-1.0, 1.0].map(|z| [x, y, z]))
            })
            .collect();
        let part = ConvexPart::from_points("cube", &points, &HullParams::default()).expect("cube");
        let model = Arc::new(CollisionModel::from_parts(vec![part]).expect("model"));
        let id = EntityId {
            index: 1,
            generation: 0,
        };
        let mut pool = GeomPool::new();
        let mut stats = CollisionStats::default();
        for _ in 0..3 {
            let mut slots = pool.take_slots(1);
            slots[0] = Some(Geom::parts(pool.hull(
                0,
                id,
                &model,
                &Basis3::IDENTITY,
                &mut stats,
            )));
            let capacity = pool.hulls.capacity();
            assert!(capacity > 0);
            pool.recycle(&mut slots);
            assert_eq!(pool.hulls.capacity(), capacity);
            pool.put_slots(slots);
        }
        assert_eq!(stats.hulls_kept, 2);
    }
}
