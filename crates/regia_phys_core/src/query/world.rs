// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/physics_world.c (b3World_OverlapAABB, b3World_OverlapShape, b3World_CastRay, b3World_CastRayClosest,
// b3World_CastShape, the _Static variants, b3World_CastMover, b3World_CollideMover) and
// include/box3d/collision.h (b3ShouldQueryCollide), MIT licence.
//! World queries over a [`BroadPhasePairs`]: AABB and shape overlaps, ray and shape casts (every hit
//! or the closest), the static-only variants, the character-mover cast and collide (for a capsule,
//! and for any rounded hull through [`cast_mover_shape`] and [`collide_mover_shape`]), and the closest
//! point within a radius.
//!
//! The trees find candidates; the per-shape work goes through [`ShapeLookup`], which the world (or a
//! test) implements for its shapes. Each query visits the static, kinematic and dynamic trees in that
//! order and filters with [`QueryFilter::accepts_role`] (Box3D's `b3ShouldQueryCollide`, with the
//! query-only rule).
//!
//! **Geometry.** [`QueryFilter::geometry`] picks the simple or complex geometry; the query hands it to
//! the lookup's `*_geometry` methods. The trees cull with the boxes their owner inserted, so an owner
//! with complex geometry inserts the union of the simple and complex boxes.
//!
//! **Order.** Results never depend on tree layout:
//! - overlaps are sorted by proxy id;
//! - every-hit casts are sorted by `(fraction, proxy id)`;
//! - closest casts and the closest point keep the lowest `(fraction or distance, proxy id)`. The tree
//!   prunes a subtree only when it starts strictly beyond the best fraction, and a hit at fraction `0`
//!   does not end the walk, so a lower id at the same fraction is never skipped.
//!
//! Queries read the trees as they are: after moving proxies, call
//! [`BroadPhasePairs::update_pairs`] or [`BroadPhasePairs::refit_trees`] first.

use core::cmp::Ordering;

use crate::aabb_tree::{BoxCastInput, RayCastInput};
use crate::body::{QueryGeometry, ShapeRole};
use crate::float::{det_clamp, det_cmp, det_max};
use crate::linalg::{Aabb, Vec3};
use crate::pairs::{BroadPhasePairs, PairFilter, ProxyKind};

/// The trees in query order.
const ALL_KINDS: [ProxyKind; 3] = [ProxyKind::Static, ProxyKind::Kinematic, ProxyKind::Dynamic];
const STATIC_ONLY: [ProxyKind; 1] = [ProxyKind::Static];

/// Which proxies a query sees (Box3D's `b3QueryFilter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct QueryFilter {
    /// The categories the query belongs to; a proxy's mask must share one.
    pub category_bits: u64,
    /// The categories the query sees; a proxy's category must share one.
    pub mask_bits: u64,
    /// Which geometry the per-shape tests use (default [`QueryGeometry::Simple`]).
    pub geometry: QueryGeometry,
}

impl QueryFilter {
    /// Sees everything, with simple geometry.
    pub const DEFAULT: Self = Self {
        category_bits: 1,
        mask_bits: u64::MAX,
        geometry: QueryGeometry::Simple,
    };

    /// Box3D's `b3ShouldQueryCollide`: the proxy's category must share a bit with the query's mask,
    /// and the proxy's mask with the query's category.
    pub fn accepts(self, shape: PairFilter) -> bool {
        (shape.category_bits & self.mask_bits) != 0 && (shape.mask_bits & self.category_bits) != 0
    }

    /// [`QueryFilter::accepts`] for a shape of `role`. A [`ShapeRole::QueryOnly`] shape exists only to
    /// be queried, so its own `mask_bits` (which says what it collides with) is ignored: only its
    /// `category_bits` is tested against the query's `mask_bits`. Solid and sensor shapes take the full
    /// two-way test.
    pub fn accepts_role(self, shape: PairFilter, role: ShapeRole) -> bool {
        match role {
            ShapeRole::QueryOnly => (shape.category_bits & self.mask_bits) != 0,
            ShapeRole::Solid | ShapeRole::Sensor => self.accepts(shape),
        }
    }
}

impl Default for QueryFilter {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A convex query shape: the hull of `points`, rounded by `radius` (Box3D's `b3ShapeProxy`). A sphere
/// is one point, a capsule two.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryShape<'a> {
    /// The hull points, world space.
    pub points: &'a [Vec3],
    /// The rounding radius.
    pub radius: f32,
}

impl QueryShape<'_> {
    /// The bounding box of the rounded hull, or `None` with no points.
    pub fn aabb(&self) -> Option<Aabb> {
        let (first, rest) = self.points.split_first()?;
        let mut lower = *first;
        let mut upper = *first;
        for p in rest {
            lower = lower.min(*p);
            upper = upper.max(*p);
        }
        Some(Aabb { lower, upper }.inflate(self.radius))
    }
}

/// A capsule (Box3D's `b3Capsule`), the character mover's shape.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Capsule {
    /// First segment end, world space.
    pub center1: Vec3,
    /// Second segment end, world space.
    pub center2: Vec3,
    /// Radius.
    pub radius: f32,
}

/// A shape cast for [`ShapeLookup::shape_cast`] (Box3D's `b3ShapeCastInput`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeCastInput<'a> {
    /// The swept shape at the start of the cast.
    pub shape: QueryShape<'a>,
    /// The full translation.
    pub translation: Vec3,
    /// The fraction of `translation` to search.
    pub max_fraction: f32,
    /// Allow a rounded shape to sink into the target before the hit is reported (the mover's
    /// behavior).
    pub can_encroach: bool,
}

/// One shape's cast result (Box3D's `b3CastOutput`, reduced).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeHit {
    /// The hit fraction in `[0, max_fraction]`.
    pub fraction: f32,
    /// The hit point, world space.
    pub point: Vec3,
    /// The surface normal at the hit.
    pub normal: Vec3,
}

/// A cast result with its proxy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CastHit {
    /// The proxy hit.
    pub id: u32,
    /// The hit fraction.
    pub fraction: f32,
    /// The hit point, world space.
    pub point: Vec3,
    /// The surface normal at the hit.
    pub normal: Vec3,
}

impl CastHit {
    fn new(id: u32, hit: ShapeHit) -> Self {
        Self {
            id,
            fraction: hit.fraction,
            point: hit.point,
            normal: hit.normal,
        }
    }

    /// `(fraction, id)` order.
    fn order(&self, other: &Self) -> Ordering {
        det_cmp(self.fraction, other.fraction).then(self.id.cmp(&other.id))
    }
}

/// A plane the mover touches (Box3D's `b3PlaneResult`): the plane `normal . x = offset` and the
/// contact point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoverPlane {
    /// The plane normal, pointing at the mover.
    pub normal: Vec3,
    /// The plane offset.
    pub offset: f32,
    /// The closest point on the shape.
    pub point: Vec3,
}

/// A mover plane with its proxy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoverHit {
    /// The proxy touched.
    pub id: u32,
    /// The plane.
    pub plane: MoverPlane,
}

/// The closest point found by [`closest_point`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClosestHit {
    /// The proxy.
    pub id: u32,
    /// The closest point on its shape.
    pub point: Vec3,
    /// The distance from the query point.
    pub distance: f32,
}

/// The per-shape half of the queries: the world maps a proxy id to its shape and transform. Every
/// method works in world space.
pub trait ShapeLookup {
    /// Cast the segment `origin + t * translation`, `t` in `[0, max_fraction]`, at proxy `id`'s shape.
    fn ray_cast(&self, id: u32, origin: Vec3, translation: Vec3, max_fraction: f32) -> Option<ShapeHit>;
    /// Sweep a shape at proxy `id`'s shape.
    fn shape_cast(&self, id: u32, input: &ShapeCastInput<'_>) -> Option<ShapeHit>;
    /// Whether the query shape overlaps proxy `id`'s shape.
    fn overlap(&self, id: u32, shape: &QueryShape<'_>) -> bool;
    /// The closest point on proxy `id`'s shape to `point` and its distance.
    fn closest_point(&self, id: u32, point: Vec3) -> Option<(Vec3, f32)>;
    /// Append the planes proxy `id`'s shape pushes the mover along.
    fn collide_mover(&self, id: u32, mover: &Capsule, out: &mut Vec<MoverPlane>);
    /// Append the planes proxy `id`'s shape pushes a convex mover along (a sphere, capsule or rounded
    /// hull). The default hands one or two points to [`ShapeLookup::collide_mover`] as a capsule and
    /// a hull to it as the hull's [`bounding_capsule`], whose planes keep the hull outside the shape
    /// but may report a plane the hull itself does not touch; a lookup with exact hull distances
    /// overrides it.
    fn collide_mover_shape(&self, id: u32, mover: &QueryShape<'_>, out: &mut Vec<MoverPlane>) {
        if let Some(capsule) = bounding_capsule(mover) {
            self.collide_mover(id, &capsule, out);
        }
    }
    /// Whether proxy `id`'s shape is query-only, for [`QueryFilter::accepts_role`]. The default is
    /// `false`.
    fn is_query_only(&self, _id: u32) -> bool {
        false
    }
    /// [`ShapeLookup::ray_cast`] against the geometry `geometry` selects. The default ignores it (a
    /// lookup without complex geometry answers every query with its simple geometry).
    fn ray_cast_geometry(
        &self,
        id: u32,
        origin: Vec3,
        translation: Vec3,
        max_fraction: f32,
        _geometry: QueryGeometry,
    ) -> Option<ShapeHit> {
        self.ray_cast(id, origin, translation, max_fraction)
    }
    /// [`ShapeLookup::shape_cast`] against the geometry `geometry` selects; the default ignores it.
    fn shape_cast_geometry(
        &self,
        id: u32,
        input: &ShapeCastInput<'_>,
        _geometry: QueryGeometry,
    ) -> Option<ShapeHit> {
        self.shape_cast(id, input)
    }
    /// [`ShapeLookup::overlap`] against the geometry `geometry` selects; the default ignores it.
    fn overlap_geometry(&self, id: u32, shape: &QueryShape<'_>, _geometry: QueryGeometry) -> bool {
        self.overlap(id, shape)
    }
    /// [`ShapeLookup::closest_point`] against the geometry `geometry` selects; the default ignores it.
    fn closest_point_geometry(&self, id: u32, point: Vec3, _geometry: QueryGeometry) -> Option<(Vec3, f32)> {
        self.closest_point(id, point)
    }
}

/// A capsule that contains a rounded hull: the segment between its two points farthest apart along
/// the axis of largest extent, with the radius grown to the farthest point's distance from that
/// segment. One point gives a sphere, two the exact capsule. `None` with no points.
pub fn bounding_capsule(shape: &QueryShape<'_>) -> Option<Capsule> {
    let aabb = shape.aabb()?;
    match shape.points {
        [] => None,
        [p] => Some(Capsule {
            center1: *p,
            center2: *p,
            radius: shape.radius,
        }),
        [a, b] => Some(Capsule {
            center1: *a,
            center2: *b,
            radius: shape.radius,
        }),
        points => {
            let e = aabb.upper - aabb.lower;
            let axis = if e.x >= e.y && e.x >= e.z {
                Vec3::X
            } else if e.y >= e.z {
                Vec3::Y
            } else {
                Vec3::Z
            };
            let mut lo = points[0];
            let mut hi = points[0];
            for p in points {
                if p.dot(axis) < lo.dot(axis) {
                    lo = *p;
                }
                if p.dot(axis) > hi.dot(axis) {
                    hi = *p;
                }
            }
            let mut reach = 0.0f32;
            for p in points {
                reach = det_max(reach, segment_distance(lo, hi, *p));
            }
            Some(Capsule {
                center1: lo,
                center2: hi,
                radius: reach + shape.radius,
            })
        }
    }
}

/// Distance from `p` to the segment `a b`.
fn segment_distance(a: Vec3, b: Vec3, p: Vec3) -> f32 {
    let d = b - a;
    let l2 = d.length_squared();
    let t = if l2 > 0.0 {
        det_clamp((p - a).dot(d) / l2, 0.0, 1.0)
    } else {
        0.0
    };
    (p - (a + t * d)).length()
}

fn accepts(bp: &BroadPhasePairs, id: u32, filter: QueryFilter, query_only: bool) -> bool {
    let role = if query_only {
        ShapeRole::QueryOnly
    } else {
        ShapeRole::Solid
    };
    bp.filter(id).is_some_and(|f| filter.accepts_role(f, role))
}

/// The fraction a closest search hands back to the tree: the best so far clips the walk, but `0` would
/// stop it, so a zero best leaves the walk unclipped.
fn clip_value(best: Option<&CastHit>) -> f32 {
    match best {
        Some(b) if b.fraction > 0.0 => b.fraction,
        _ => -1.0,
    }
}

fn keep_lower(best: &mut Option<CastHit>, hit: CastHit) {
    if best.is_none_or(|b| hit.order(&b) == Ordering::Less) {
        *best = Some(hit);
    }
}

fn overlap_aabb_in(
    bp: &BroadPhasePairs,
    kinds: &[ProxyKind],
    aabb: Aabb,
    filter: QueryFilter,
    is_query_only: &dyn Fn(u32) -> bool,
    out: &mut Vec<u32>,
) {
    let start = out.len();
    for &kind in kinds {
        bp.tree(kind).query(aabb, filter.mask_bits, false, |_, user| {
            let id = user as u32;
            if accepts(bp, id, filter, is_query_only(id)) {
                out.push(id);
            }
            true
        });
    }
    out[start..].sort_unstable();
}

/// Append every proxy whose fat box overlaps `aabb`, sorted by id (`b3World_OverlapAABB`). There is no
/// lookup, so every proxy takes the two-way filter test; [`overlap_aabb_lookup`] applies the
/// query-only rule.
pub fn overlap_aabb(bp: &BroadPhasePairs, aabb: Aabb, filter: QueryFilter, out: &mut Vec<u32>) {
    overlap_aabb_in(bp, &ALL_KINDS, aabb, filter, &|_| false, out);
}

/// [`overlap_aabb`] over static proxies only.
pub fn overlap_aabb_static(bp: &BroadPhasePairs, aabb: Aabb, filter: QueryFilter, out: &mut Vec<u32>) {
    overlap_aabb_in(bp, &STATIC_ONLY, aabb, filter, &|_| false, out);
}

/// [`overlap_aabb`] with each proxy's role from `shapes`, so query-only proxies take the one-way
/// filter test of [`QueryFilter::accepts_role`].
pub fn overlap_aabb_lookup(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    aabb: Aabb,
    filter: QueryFilter,
    out: &mut Vec<u32>,
) {
    overlap_aabb_in(bp, &ALL_KINDS, aabb, filter, &|id| shapes.is_query_only(id), out);
}

fn overlap_shape_in(
    bp: &BroadPhasePairs,
    kinds: &[ProxyKind],
    shapes: &impl ShapeLookup,
    shape: &QueryShape<'_>,
    filter: QueryFilter,
    out: &mut Vec<u32>,
) {
    let Some(aabb) = shape.aabb() else { return };
    let start = out.len();
    overlap_aabb_in(bp, kinds, aabb, filter, &|id| shapes.is_query_only(id), out);
    let mut keep = start;
    for k in start..out.len() {
        let id = out[k];
        if shapes.overlap_geometry(id, shape, filter.geometry) {
            out[keep] = id;
            keep += 1;
        }
    }
    out.truncate(keep);
}

/// Append every proxy whose shape overlaps `shape`, sorted by id (`b3World_OverlapShape`).
pub fn overlap_shape(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    shape: &QueryShape<'_>,
    filter: QueryFilter,
    out: &mut Vec<u32>,
) {
    overlap_shape_in(bp, &ALL_KINDS, shapes, shape, filter, out);
}

/// [`overlap_shape`] over static proxies only.
pub fn overlap_shape_static(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    shape: &QueryShape<'_>,
    filter: QueryFilter,
    out: &mut Vec<u32>,
) {
    overlap_shape_in(bp, &STATIC_ONLY, shapes, shape, filter, out);
}

/// What every tree walk needs besides its shape and callbacks.
struct Walk<'a, S> {
    bp: &'a BroadPhasePairs,
    kinds: &'a [ProxyKind],
    shapes: &'a S,
    filter: QueryFilter,
}

impl<S: ShapeLookup> Walk<'_, S> {
    /// Walk the trees with the segment `origin + t * translation`; `on_hit` sees each shape hit and
    /// returns the tree clip value, and `clip` gives the starting fraction for the next tree.
    fn ray(
        &self,
        origin: Vec3,
        translation: Vec3,
        mut on_hit: impl FnMut(CastHit) -> f32,
        mut clip: impl FnMut() -> f32,
    ) {
        for &kind in self.kinds {
            let max_fraction = match clip() {
                c if c > 0.0 => c,
                _ => 1.0,
            };
            let input = RayCastInput {
                origin,
                translation,
                max_fraction,
            };
            self.bp
                .tree(kind)
                .ray_cast(&input, self.filter.mask_bits, false, |_, _, user| {
                    let id = user as u32;
                    if !accepts(self.bp, id, self.filter, self.shapes.is_query_only(id)) {
                        return -1.0;
                    }
                    match self
                        .shapes
                        .ray_cast_geometry(id, origin, translation, 1.0, self.filter.geometry)
                    {
                        Some(hit) => on_hit(CastHit::new(id, hit)),
                        None => -1.0,
                    }
                });
        }
    }

    /// Walk the trees with the shape's swept box; `accept` can veto a proxy, `on_hit` sees each shape
    /// hit and returns the tree clip value, and `clip` gives the starting fraction for the next tree.
    fn shape(
        &self,
        input: &ShapeCastInput<'_>,
        mut accept: impl FnMut(u32) -> bool,
        mut on_hit: impl FnMut(CastHit) -> f32,
        mut clip: impl FnMut() -> f32,
    ) {
        let Some(aabb) = input.shape.aabb() else { return };
        for &kind in self.kinds {
            let max_fraction = match clip() {
                c if c > 0.0 => c,
                _ => input.max_fraction,
            };
            let tree_input = BoxCastInput {
                aabb,
                translation: input.translation,
                max_fraction,
            };
            self.bp
                .tree(kind)
                .box_cast(&tree_input, self.filter.mask_bits, false, |_, _, user| {
                    let id = user as u32;
                    if !accepts(self.bp, id, self.filter, self.shapes.is_query_only(id)) || !accept(id) {
                        return -1.0;
                    }
                    match self.shapes.shape_cast_geometry(id, input, self.filter.geometry) {
                        Some(hit) => on_hit(CastHit::new(id, hit)),
                        None => -1.0,
                    }
                });
        }
    }
}

fn cast_ray_in(
    bp: &BroadPhasePairs,
    kinds: &[ProxyKind],
    shapes: &impl ShapeLookup,
    origin: Vec3,
    translation: Vec3,
    filter: QueryFilter,
    out: &mut Vec<CastHit>,
) {
    let start = out.len();
    Walk {
        bp,
        kinds,
        shapes,
        filter,
    }
    .ray(
        origin,
        translation,
        |hit| {
            out.push(hit);
            -1.0
        },
        || 1.0,
    );
    out[start..].sort_unstable_by(CastHit::order);
}

/// Append every shape the segment `origin .. origin + translation` hits, sorted by `(fraction, id)`
/// (`b3World_CastRay` with a callback that never clips).
pub fn cast_ray(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    origin: Vec3,
    translation: Vec3,
    filter: QueryFilter,
    out: &mut Vec<CastHit>,
) {
    cast_ray_in(bp, &ALL_KINDS, shapes, origin, translation, filter, out);
}

/// [`cast_ray`] over static proxies only.
pub fn cast_ray_static(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    origin: Vec3,
    translation: Vec3,
    filter: QueryFilter,
    out: &mut Vec<CastHit>,
) {
    cast_ray_in(bp, &STATIC_ONLY, shapes, origin, translation, filter, out);
}

/// The first hit along the segment, ties to the lower id (`b3World_CastRayClosest`).
pub fn cast_ray_closest(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    origin: Vec3,
    translation: Vec3,
    filter: QueryFilter,
) -> Option<CastHit> {
    let best = core::cell::Cell::new(None::<CastHit>);
    let walk = Walk {
        bp,
        kinds: &ALL_KINDS,
        shapes,
        filter,
    };
    walk.ray(
        origin,
        translation,
        |hit| {
            let mut b = best.get();
            keep_lower(&mut b, hit);
            best.set(b);
            clip_value(b.as_ref())
        },
        || clip_value(best.get().as_ref()),
    );
    best.get()
}

fn cast_shape_in(
    bp: &BroadPhasePairs,
    kinds: &[ProxyKind],
    shapes: &impl ShapeLookup,
    shape: &QueryShape<'_>,
    translation: Vec3,
    filter: QueryFilter,
    out: &mut Vec<CastHit>,
) {
    let input = ShapeCastInput {
        shape: *shape,
        translation,
        max_fraction: 1.0,
        can_encroach: false,
    };
    let start = out.len();
    Walk {
        bp,
        kinds,
        shapes,
        filter,
    }
    .shape(
        &input,
        |_| true,
        |hit| {
            out.push(hit);
            -1.0
        },
        || -1.0,
    );
    out[start..].sort_unstable_by(CastHit::order);
}

/// Append every shape the swept `shape` hits along `translation`, sorted by `(fraction, id)`
/// (`b3World_CastShape` with a callback that never clips).
pub fn cast_shape(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    shape: &QueryShape<'_>,
    translation: Vec3,
    filter: QueryFilter,
    out: &mut Vec<CastHit>,
) {
    cast_shape_in(bp, &ALL_KINDS, shapes, shape, translation, filter, out);
}

/// [`cast_shape`] over static proxies only.
pub fn cast_shape_static(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    shape: &QueryShape<'_>,
    translation: Vec3,
    filter: QueryFilter,
    out: &mut Vec<CastHit>,
) {
    cast_shape_in(bp, &STATIC_ONLY, shapes, shape, translation, filter, out);
}

/// The first shape the swept `shape` hits, ties to the lower id.
pub fn cast_shape_closest(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    shape: &QueryShape<'_>,
    translation: Vec3,
    filter: QueryFilter,
) -> Option<CastHit> {
    let input = ShapeCastInput {
        shape: *shape,
        translation,
        max_fraction: 1.0,
        can_encroach: false,
    };
    let best = core::cell::Cell::new(None::<CastHit>);
    let walk = Walk {
        bp,
        kinds: &ALL_KINDS,
        shapes,
        filter,
    };
    walk.shape(
        &input,
        |_| true,
        |hit| {
            let mut b = best.get();
            keep_lower(&mut b, hit);
            best.set(b);
            clip_value(b.as_ref())
        },
        || clip_value(best.get().as_ref()),
    );
    best.get()
}

/// How far the mover can travel along `translation` before it hits something, as a fraction in
/// `[0, 1]` (`1` when nothing is hit). Shapes the mover already overlaps (fraction `0`) are ignored,
/// and `accept` can veto a proxy (`b3World_CastMover`).
pub fn cast_mover(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    mover: &Capsule,
    translation: Vec3,
    filter: QueryFilter,
    accept: impl FnMut(u32) -> bool,
) -> f32 {
    let centers = [mover.center1, mover.center2];
    let shape = QueryShape {
        points: &centers,
        radius: mover.radius,
    };
    cast_mover_shape(bp, shapes, &shape, translation, filter, accept)
}

/// [`cast_mover`] for any convex mover: a sphere (one point), a capsule (two) or a rounded hull.
pub fn cast_mover_shape(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    mover: &QueryShape<'_>,
    translation: Vec3,
    filter: QueryFilter,
    accept: impl FnMut(u32) -> bool,
) -> f32 {
    let input = ShapeCastInput {
        shape: *mover,
        translation,
        max_fraction: 1.0,
        can_encroach: mover.radius > 0.0,
    };
    let fraction = core::cell::Cell::new(1.0f32);
    let walk = Walk {
        bp,
        kinds: &ALL_KINDS,
        shapes,
        filter,
    };
    walk.shape(
        &input,
        accept,
        |hit| {
            if hit.fraction > 0.0 && hit.fraction < fraction.get() {
                fraction.set(hit.fraction);
            }
            -1.0
        },
        || fraction.get(),
    );
    fraction.get()
}

/// Append the planes of every shape touching the mover, grouped by proxy id in ascending order
/// (`b3World_CollideMover`).
pub fn collide_mover(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    mover: &Capsule,
    filter: QueryFilter,
    out: &mut Vec<MoverHit>,
) {
    let r = Vec3::new(mover.radius, mover.radius, mover.radius);
    let aabb = Aabb {
        lower: mover.center1.min(mover.center2) - r,
        upper: mover.center1.max(mover.center2) + r,
    };
    let mut ids = Vec::new();
    overlap_aabb_in(
        bp,
        &ALL_KINDS,
        aabb,
        filter,
        &|id| shapes.is_query_only(id),
        &mut ids,
    );
    let mut planes = Vec::new();
    for id in ids {
        planes.clear();
        shapes.collide_mover(id, mover, &mut planes);
        out.extend(planes.iter().map(|&plane| MoverHit { id, plane }));
    }
}

/// [`collide_mover`] for any convex mover, through [`ShapeLookup::collide_mover_shape`]; proxies in
/// ascending id order.
pub fn collide_mover_shape(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    mover: &QueryShape<'_>,
    filter: QueryFilter,
    out: &mut Vec<MoverHit>,
) {
    let Some(aabb) = mover.aabb() else { return };
    let mut ids = Vec::new();
    overlap_aabb_in(
        bp,
        &ALL_KINDS,
        aabb,
        filter,
        &|id| shapes.is_query_only(id),
        &mut ids,
    );
    let mut planes = Vec::new();
    for id in ids {
        planes.clear();
        shapes.collide_mover_shape(id, mover, &mut planes);
        out.extend(planes.iter().map(|&plane| MoverHit { id, plane }));
    }
}

/// The closest shape point within `radius` of `point`, ties to the lower id: the proxies whose fat
/// boxes reach the sphere's box, then each shape's distance.
pub fn closest_point(
    bp: &BroadPhasePairs,
    shapes: &impl ShapeLookup,
    point: Vec3,
    radius: f32,
    filter: QueryFilter,
) -> Option<ClosestHit> {
    let aabb = Aabb {
        lower: point,
        upper: point,
    }
    .inflate(radius);
    let mut ids = Vec::new();
    overlap_aabb_in(
        bp,
        &ALL_KINDS,
        aabb,
        filter,
        &|id| shapes.is_query_only(id),
        &mut ids,
    );
    let mut best: Option<ClosestHit> = None;
    for id in ids {
        let Some((p, distance)) = shapes.closest_point_geometry(id, point, filter.geometry) else {
            continue;
        };
        if distance > radius {
            continue;
        }
        // Ids arrive ascending, so a strict `<` keeps the lower id on a tie.
        if best.is_none_or(|b| distance < b.distance) {
            best = Some(ClosestHit {
                id,
                point: p,
                distance,
            });
        }
    }
    best
}
