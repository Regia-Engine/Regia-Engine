// SPDX-License-Identifier: MPL-2.0
//! [`HullScanHits`]: a [`super::SegmentHits`] over seam and physics-core hulls (ADR-15628).
//!
//! Each part is tested with `swept_sphere_planes`, not with the part's bounding sphere. The sphere
//! is only a reject: a segment that misses the expanded bound misses the part, and a segment that
//! reaches the bound still has to meet the planes. A `ColliderShape::Hull` with no `CollisionModel`
//! is the seam's bounding-sphere stand-in and is not a hit. A real sphere, a box hull and a
//! half-space are hits. Capsules, triangle meshes and height fields are skipped rather than
//! replaced by a sphere.
//!
//! Candidates come from `SegmentGrid` (16 m cells). The grid is XZ only and is allowed to return
//! extras; when it cannot answer, the scan walks every part. The earliest `t` wins. Equal `t`
//! keeps the earlier part in insertion order, which for [`HullScanHits::from_seam`] is
//! `Seam::geometries` order (controllers, then bodies, each by ascending entity index) and then
//! part index. The body id is the entity index. Queries are within one generation: two live
//! entities do not share an index.

use regia_phys_core::geom::model::CollisionModel;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::linalg::{Aabb, Transform, Vec3};
use regia_phys_core::query::segment_grid::{SegmentGrid, SegmentGridItem, SegmentGridParams};
use regia_phys_core::query::sphere_entry::{swept_sphere_misses_bound, swept_sphere_planes_posed};
use regia_phys_core::seam::Seam;
use regia_phys_core::types::ColliderShape;

use crate::math;

use super::{Hit, HitTarget, SegmentHits, SegmentQuery};

#[derive(Clone, Debug)]
enum Solid {
    Planes {
        planes: Vec<[f32; 4]>,
        bound_centre: Vec3,
        /// Negative disables the sphere reject (a half-space has no finite bound).
        bound_radius: f32,
    },
    Sphere {
        center: Vec3,
        radius: f32,
    },
}

#[derive(Clone, Debug)]
struct Entry {
    body: u32,
    part: u32,
    pose: Transform,
    solid: Solid,
}

impl Entry {
    fn grid_item(&self, slot: u32) -> SegmentGridItem {
        let (local, reach) = match &self.solid {
            Solid::Planes {
                bound_centre,
                bound_radius,
                ..
            } => (*bound_centre, grid_reach(*bound_radius)),
            Solid::Sphere { center, radius } => (*center, grid_reach(*radius)),
        };
        let world = self.pose.apply(local);
        SegmentGridItem {
            slot,
            x: world.x,
            z: world.z,
            reach,
        }
    }
}

fn grid_reach(radius: f32) -> f32 {
    if radius < 0.0 { f32::NAN } else { radius }
}

fn compose(parent: Transform, local: Transform) -> Transform {
    Transform {
        p: parent.apply(local.p),
        q: parent.q.mul_quat(local.q),
    }
}

fn aabb_bound(aabb: Aabb) -> (Vec3, f32) {
    let centre = (aabb.lower + aabb.upper).scale(0.5);
    let extent = aabb.upper - centre;
    (centre, extent.length())
}

fn query_is_finite(q: &SegmentQuery) -> bool {
    q.from.iter().all(|v| v.is_finite())
        && q.to.iter().all(|v| v.is_finite())
        && q.radius_m.is_finite()
        && q.radius_m >= 0.0
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Swept sphere against a sphere. Same operation order as the reference body-sphere test.
fn sphere_contact(center: [f32; 3], radius: f32, q: &SegmentQuery) -> Option<(f32, [f32; 3])> {
    if !radius.is_finite() || radius < 0.0 || center.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let rr = q.radius_m + radius;
    let m = [
        q.from[0] - center[0],
        q.from[1] - center[1],
        q.from[2] - center[2],
    ];
    let d = [q.to[0] - q.from[0], q.to[1] - q.from[1], q.to[2] - q.from[2]];
    let a = dot3(d, d);
    let b = dot3(m, d);
    let c = dot3(m, m) - rr * rr;
    if b >= 0.0 || (c > 0.0 && a <= 0.0) {
        return None;
    }
    let t = if c <= 0.0 {
        0.0
    } else {
        let disc = b * b - a * c;
        if disc < 0.0 {
            return None;
        }
        let t = (-b - math::sqrt(disc)) / a;
        if t > 1.0 {
            return None;
        }
        crate::float::det_max(t, 0.0)
    };
    let point = [q.from[0] + d[0] * t, q.from[1] + d[1] * t, q.from[2] + d[2] * t];
    let n = [point[0] - center[0], point[1] - center[1], point[2] - center[2]];
    let len = math::sqrt(dot3(n, n));
    let normal = if len > 1.0e-12 {
        [n[0] / len, n[1] / len, n[2] / len]
    } else {
        [0.0, 1.0, 0.0]
    };
    Some((t, normal))
}

fn contact_at(q: &SegmentQuery, t: f32, normal: [f32; 3], body: u32, part: u32, plane: u32) -> HullContact {
    let d = [q.to[0] - q.from[0], q.to[1] - q.from[1], q.to[2] - q.from[2]];
    HullContact {
        t,
        point: [q.from[0] + d[0] * t, q.from[1] + d[1] * t, q.from[2] + d[2] * t],
        normal,
        body,
        part,
        plane,
    }
}

/// One swept-sphere contact against a filed part.
///
/// `point` is the sphere centre. `plane` is the entered face; a real sphere reports `0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HullContact {
    /// Fraction of the segment, in `[0, 1]`.
    pub t: f32,
    /// Sphere centre at contact.
    pub point: [f32; 3],
    /// Outward unit normal in world space.
    pub normal: [f32; 3],
    /// Body id. For a seam part this is the entity index.
    pub body: u32,
    /// Part index within that body, in insertion order.
    pub part: u32,
    /// Entered plane. `0` when the part is a real sphere.
    pub plane: u32,
}

/// Swept-sphere hits against convex hull parts, real spheres and half-spaces.
///
/// Pair it with a world `LinearScanHits` through the `(world, bodies)` [`super::SegmentHits`] when the
/// shot should also see ground and props. The grid and its scratch live on the value and
/// are rebuilt when the part list changes; a query does not allocate once those buffers have grown
/// to the part count.
#[derive(Debug, Clone)]
pub struct HullScanHits {
    entries: Vec<Entry>,
    revision: u64,
    grid: SegmentGrid,
    scratch: Vec<u32>,
}

impl Default for HullScanHits {
    fn default() -> Self {
        Self::new()
    }
}

impl HullScanHits {
    /// An empty scan. Nothing is a hit until parts are pushed.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            revision: 0,
            grid: SegmentGrid::new(SegmentGridParams::REGIA),
            scratch: Vec::new(),
        }
    }

    /// Drop every part. The grid is rebuilt on the next query.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bump();
    }

    /// How many parts are stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether [`Self::len`] is zero.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// One convex part. `planes` are local to `pose`. A negative `bound_radius` disables the
    /// sphere reject. Empty `planes` are not stored.
    pub fn push_planes(
        &mut self,
        body: u32,
        part: u32,
        pose: Transform,
        planes: Vec<[f32; 4]>,
        bound_centre: Vec3,
        bound_radius: f32,
    ) {
        self.add_planes(body, part, pose, planes, bound_centre, bound_radius);
        self.bump();
    }

    fn add_planes(
        &mut self,
        body: u32,
        part: u32,
        pose: Transform,
        planes: Vec<[f32; 4]>,
        bound_centre: Vec3,
        bound_radius: f32,
    ) {
        if planes.is_empty() {
            return;
        }
        self.entries.push(Entry {
            body,
            part,
            pose,
            solid: Solid::Planes {
                planes,
                bound_centre,
                bound_radius,
            },
        });
    }

    /// One real sphere in `pose`'s frame (not a hull's bounding sphere).
    pub fn push_sphere(&mut self, body: u32, part: u32, pose: Transform, center: Vec3, radius: f32) {
        self.add_sphere(body, part, pose, center, radius);
        self.bump();
    }

    fn add_sphere(&mut self, body: u32, part: u32, pose: Transform, center: Vec3, radius: f32) {
        self.entries.push(Entry {
            body,
            part,
            pose,
            solid: Solid::Sphere { center, radius },
        });
    }

    /// Every part of `model`, in part order, posed by `pose`. The model's own bounding sphere is
    /// not a part.
    pub fn push_model(&mut self, body: u32, pose: Transform, model: &CollisionModel) {
        self.add_model(body, pose, model);
        self.bump();
    }

    fn add_model(&mut self, body: u32, pose: Transform, model: &CollisionModel) {
        for (i, part) in model.parts.iter().enumerate() {
            let centre = Vec3::new(part.centre[0], part.centre[1], part.centre[2]);
            self.add_planes(body, i as u32, pose, part.planes.clone(), centre, part.radius);
        }
    }

    /// Walk `shape` in child order.
    ///
    /// A hull uses its face planes and an AABB bounding sphere (reject only). A sphere is exact.
    /// A half-space is one plane with the reject disabled. A compound composes each child's
    /// transform. Capsules, meshes and height fields are skipped.
    pub fn push_shape(&mut self, body: u32, pose: Transform, shape: &Shape) {
        let mut part = 0u32;
        self.add_shape(body, pose, shape, &mut part);
        self.bump();
    }

    fn add_shape(&mut self, body: u32, pose: Transform, shape: &Shape, part: &mut u32) {
        match shape {
            Shape::Sphere(sphere) => {
                self.add_sphere(body, *part, pose, sphere.center, sphere.radius);
                *part = part.wrapping_add(1);
            }
            Shape::Hull(hull) => {
                let planes = hull
                    .planes
                    .iter()
                    .map(|plane| [plane.normal.x, plane.normal.y, plane.normal.z, plane.offset])
                    .collect();
                let (centre, radius) = aabb_bound(hull.aabb);
                self.add_planes(body, *part, pose, planes, centre, radius);
                *part = part.wrapping_add(1);
            }
            Shape::HalfSpace(plane) => {
                self.add_planes(
                    body,
                    *part,
                    pose,
                    vec![[plane.normal.x, plane.normal.y, plane.normal.z, plane.offset]],
                    Vec3::ZERO,
                    -1.0,
                );
                *part = part.wrapping_add(1);
            }
            Shape::Compound(compound) => {
                for child in compound.children() {
                    self.add_shape(body, compose(pose, child.transform), &child.shape, part);
                }
            }
            Shape::Capsule(_) | Shape::Mesh(_) | Shape::HeightField(_) => {}
        }
    }

    /// Parts for every live seam geometry.
    ///
    /// A hull collider with a `CollisionModel` contributes that model's parts and not the solver
    /// shape, so the part order is the model's order. A hull collider without a model contributes
    /// nothing (the stored shape is the bounding-sphere stand-in). A sphere or box collider
    /// contributes the solver shape. `ColliderShape::None` contributes nothing.
    #[must_use]
    pub fn from_seam(seam: &Seam) -> Self {
        let mut hits = Self::new();
        for geo in seam.geometries() {
            let body = geo.entity.index;
            match geo.collider {
                ColliderShape::None => {}
                ColliderShape::Hull { .. } => {
                    if let Some(model) = geo.hull {
                        hits.add_model(body, geo.transform, model);
                    }
                }
                ColliderShape::Sphere { .. } | ColliderShape::Box { .. } => {
                    hits.add_shape(body, geo.transform, geo.shape, &mut 0);
                }
            }
        }
        hits.bump();
        hits
    }

    fn ensure_grid(&mut self) {
        if self.grid.is_current(self.revision) {
            return;
        }
        let revision = self.revision;
        let items: Vec<SegmentGridItem> = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, entry)| entry.grid_item(i as u32))
            .collect();
        self.grid.build(revision, items);
    }

    fn consider(&self, query: &SegmentQuery, slot: usize, best: &mut Option<HullContact>) {
        let Some(entry) = self.entries.get(slot) else {
            return;
        };
        if query.ignore_body == Some(entry.body) {
            return;
        }
        let origin = Vec3::new(query.from[0], query.from[1], query.from[2]);
        let translation = Vec3::new(
            query.to[0] - query.from[0],
            query.to[1] - query.from[1],
            query.to[2] - query.from[2],
        );
        let (t, normal, plane) = match &entry.solid {
            Solid::Planes {
                planes,
                bound_centre,
                bound_radius,
            } => {
                let centre = entry.pose.apply(*bound_centre);
                if swept_sphere_misses_bound(origin, translation, query.radius_m, centre, *bound_radius) {
                    return;
                }
                let Some(hit) =
                    swept_sphere_planes_posed(entry.pose, origin, translation, query.radius_m, planes)
                else {
                    return;
                };
                (hit.t, [hit.normal.x, hit.normal.y, hit.normal.z], hit.plane)
            }
            Solid::Sphere { center, radius } => {
                let world = entry.pose.apply(*center);
                let Some((t, normal)) = sphere_contact([world.x, world.y, world.z], *radius, query) else {
                    return;
                };
                (t, normal, 0)
            }
        };
        if !t.is_finite() || !(0.0..=1.0).contains(&t) {
            return;
        }
        if best.as_ref().is_some_and(|hit| t >= hit.t) {
            return;
        }
        *best = Some(contact_at(query, t, normal, entry.body, entry.part, plane));
    }

    fn scan_slots(&self, query: &SegmentQuery, slots: Option<&[u32]>) -> Option<HullContact> {
        let mut best = None;
        if let Some(slots) = slots {
            for slot in slots {
                self.consider(query, *slot as usize, &mut best);
            }
        } else {
            for slot in 0..self.entries.len() {
                self.consider(query, slot, &mut best);
            }
        }
        best
    }

    /// The earliest contact, or `None` when the sphere misses every filed part.
    ///
    /// Equal `t` keeps the earlier part. A non-finite query or a negative radius is a miss.
    #[must_use]
    pub fn cast(&mut self, query: &SegmentQuery) -> Option<HullContact> {
        let _span = tracing::trace_span!("hull_scan_cast", parts = self.entries.len()).entered();
        if !query_is_finite(query) {
            return None;
        }
        self.ensure_grid();
        let origin = [query.from[0], query.from[1], query.from[2]];
        let delta = [
            query.to[0] - query.from[0],
            query.to[1] - query.from[1],
            query.to[2] - query.from[2],
        ];
        let answered = {
            let HullScanHits { grid, scratch, .. } = self;
            grid.query(origin, delta, query.radius_m, scratch).is_some()
        };
        if answered {
            let slots = std::mem::take(&mut self.scratch);
            let mut best = None;
            for slot in &slots {
                self.consider(query, *slot as usize, &mut best);
            }
            self.scratch = slots;
            best
        } else {
            self.scan_slots(query, None)
        }
    }
}

impl SegmentHits for HullScanHits {
    fn first_hit(&mut self, query: &SegmentQuery) -> Option<Hit> {
        self.cast(query).map(|contact| Hit {
            t: contact.t,
            point: contact.point,
            normal: contact.normal,
            target: HitTarget::Body(contact.body),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use regia_phys_core::BodyType;
    use regia_phys_core::arena::EntityId;
    use regia_phys_core::body::{BodyDef, ShapeDef};
    use regia_phys_core::det_math::Mode;
    use regia_phys_core::geom::shape::Shape;
    use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
    use regia_phys_core::linalg::{Quaternion, Vec3};
    use regia_phys_core::seam::{ControllerDef, Seam, SeamParams, StandIn, hull_shape_from_model};
    use regia_phys_core::types::ColliderShape;
    use regia_phys_core::world::WorldDef;

    use super::*;

    fn box_points(center: [f32; 3], half: [f32; 3]) -> Vec<[f32; 3]> {
        let mut pts = Vec::with_capacity(8);
        for sx in [-1.0f32, 1.0] {
            for sy in [-1.0, 1.0] {
                for sz in [-1.0, 1.0] {
                    pts.push([
                        center[0] + sx * half[0],
                        center[1] + sy * half[1],
                        center[2] + sz * half[2],
                    ]);
                }
            }
        }
        pts
    }

    fn notched_model() -> CollisionModel {
        let hp = HullParams::default();
        let chassis =
            ConvexPart::from_points("chassis", &box_points([0.0, -0.15, 0.0], [2.0, 0.35, 2.0]), &hp)
                .expect("chassis");
        let turret = ConvexPart::from_points("turret", &box_points([0.0, 1.2, 0.0], [0.4, 1.0, 0.5]), &hp)
            .expect("turret");
        let fin = ConvexPart::from_points("left_fin", &box_points([-1.8, 1.1, 0.0], [0.2, 0.9, 0.5]), &hp)
            .expect("fin");
        CollisionModel::from_parts(vec![chassis, turret, fin]).expect("model")
    }

    fn shot(from: [f32; 3], to: [f32; 3], radius: f32) -> SegmentQuery {
        SegmentQuery {
            from,
            to,
            radius_m: radius,
            ignore_body: None,
        }
    }

    #[test]
    fn notch_inside_the_bounding_sphere_misses_and_the_turret_hits() {
        let model = notched_model();
        let centre = Vec3::new(model.centre[0], model.centre[1], model.centre[2]);
        let notch = Vec3::new(1.3, 1.4, 0.0);
        assert!(
            (notch - centre).length() + 0.25 < model.radius,
            "the notch fixture must sit inside the model bounding sphere"
        );
        let mut hits = HullScanHits::new();
        hits.push_model(1, Transform::IDENTITY, &model);
        let mut query = shot([1.3, 1.4, 5.0], [1.3, 1.4, -5.0], 0.05);
        assert!(hits.first_hit(&query).is_none(), "concave notch is not a hull");
        assert!(
            hits.scan_slots(&query, None).is_none(),
            "the linear scan agrees the notch is empty"
        );
        query.from = [0.0, 1.2, 5.0];
        query.to = [0.0, 1.2, -5.0];
        let hit = hits.first_hit(&query).expect("turret face");
        assert_eq!(hit.target, HitTarget::Body(1));
        assert!(
            hit.normal[2] > 0.9,
            "outward normal faces +Z, got {:?}",
            hit.normal
        );
        assert!(hit.t > 0.0 && hit.t < 1.0);
        let linear = hits.scan_slots(&query, None).expect("linear turret");
        assert_eq!(hit.t.to_bits(), linear.t.to_bits());
        assert_eq!(hit.normal, linear.normal);
        assert_eq!(hit.point, linear.point);
    }

    #[test]
    fn separated_parts_match_a_full_scan_and_ignore_body_skips() {
        let hp = HullParams::default();
        let mut hits = HullScanHits::new();
        for (i, x) in [0.0f32, 40.0, 80.0].into_iter().enumerate() {
            let part = ConvexPart::from_points("box", &box_points([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]), &hp)
                .expect("box");
            let model = CollisionModel::from_parts(vec![part]).expect("one");
            hits.push_model(
                i as u32,
                Transform::from_translation(Vec3::new(x, 0.0, 0.0)),
                &model,
            );
        }
        let query = shot([80.0, 0.0, 8.0], [80.0, 0.0, -8.0], 0.1);
        let grid = hits.first_hit(&query).expect("far box");
        let linear = hits.scan_slots(&query, None).expect("linear far box");
        assert_eq!(grid.target, HitTarget::Body(2));
        assert_eq!(grid.t.to_bits(), linear.t.to_bits());
        assert_eq!(grid.normal, linear.normal);
        let gap = shot([20.0, 0.0, 8.0], [20.0, 0.0, -8.0], 0.1);
        assert!(hits.first_hit(&gap).is_none());
        assert!(hits.scan_slots(&gap, None).is_none());
        let mut ignored = query;
        ignored.ignore_body = Some(2);
        assert!(hits.first_hit(&ignored).is_none());
        let long = shot([-4000.0, 0.0, 0.0], [4000.0, 0.0, 0.0], 0.1);
        let long_hit = hits.first_hit(&long).expect("fallback still hits the first box");
        let long_linear = hits.scan_slots(&long, None).expect("linear long");
        assert_eq!(long_hit.target, HitTarget::Body(long_linear.body));
        assert_eq!(long_hit.t.to_bits(), long_linear.t.to_bits());
    }

    #[test]
    fn equal_t_keeps_the_earlier_part_and_inside_motion_follows_the_face() {
        let hp = HullParams::default();
        let part =
            ConvexPart::from_points("box", &box_points([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]), &hp).expect("box");
        let model = CollisionModel::from_parts(vec![part]).expect("one");
        let mut hits = HullScanHits::new();
        hits.push_model(4, Transform::IDENTITY, &model);
        hits.push_model(1, Transform::IDENTITY, &model);
        let query = shot([0.0, 0.0, 5.0], [0.0, 0.0, -5.0], 0.0);
        let hit = hits.first_hit(&query).expect("first body");
        assert_eq!(hit.target, HitTarget::Body(4));
        let inside = shot([0.0, 0.0, 0.5], [0.0, 0.0, 1.5], 0.0);
        assert!(hits.first_hit(&inside).is_none(), "moving out is a miss");
        let deeper = shot([0.0, 0.0, 0.5], [0.0, 0.0, -1.0], 0.0);
        let hit = hits.first_hit(&deeper).expect("moving deeper");
        assert_eq!(hit.t, 0.0);
        assert!(hit.normal[2] > 0.9);
    }

    #[test]
    fn from_seam_uses_model_parts_and_real_spheres_not_the_stand_in() {
        let model = Arc::new(notched_model());
        let shape = hull_shape_from_model(&model);
        let mut seam = Seam::new(
            WorldDef {
                mode: Mode::Strict,
                gravity: Vec3::ZERO,
                enable_sleep: false,
                ..WorldDef::default()
            },
            SeamParams::default(),
        );
        seam.add_controller_with_hull(
            &ControllerDef {
                entity: EntityId {
                    index: 3,
                    generation: 1,
                },
                position: Vec3::ZERO,
                rotation: Quaternion::IDENTITY,
                velocity: Vec3::ZERO,
                shape,
                mass: 2000.0,
                stand_in: StandIn::Kinematic,
            },
            Some(Arc::clone(&model)),
        )
        .expect("controller");
        let sphere = ColliderShape::Sphere { radius: 0.5 };
        let body = BodyDef::new(
            BodyType::Kinematic,
            Vec3::new(10.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        seam.create_body(
            EntityId {
                index: 9,
                generation: 1,
            },
            &body,
            sphere,
        )
        .expect("sphere");

        let mut hits = HullScanHits::from_seam(&seam);
        assert!(
            hits.first_hit(&shot([1.3, 1.4, 5.0], [1.3, 1.4, -5.0], 0.05))
                .is_none()
        );
        let turret = hits
            .first_hit(&shot([0.0, 1.2, 5.0], [0.0, 1.2, -5.0], 0.05))
            .expect("turret");
        assert_eq!(turret.target, HitTarget::Body(3));
        let sphere_hit = hits
            .first_hit(&shot([10.0, 0.0, 5.0], [10.0, 0.0, -5.0], 0.0))
            .expect("sphere");
        assert_eq!(sphere_hit.target, HitTarget::Body(9));

        let mut bare = Seam::new(
            WorldDef {
                mode: Mode::Strict,
                gravity: Vec3::ZERO,
                enable_sleep: false,
                ..WorldDef::default()
            },
            SeamParams::default(),
        );
        bare.add_controller(&ControllerDef {
            entity: EntityId {
                index: 3,
                generation: 1,
            },
            position: Vec3::ZERO,
            rotation: Quaternion::IDENTITY,
            velocity: Vec3::ZERO,
            shape,
            mass: 2000.0,
            stand_in: StandIn::Kinematic,
        })
        .expect("stand-in");
        let mut bare_hits = HullScanHits::from_seam(&bare);
        assert!(
            bare_hits
                .first_hit(&shot([0.0, 0.0, 8.0], [0.0, 0.0, -8.0], 0.05))
                .is_none(),
            "a hull with no model is not its bounding sphere"
        );
        assert!(bare_hits.is_empty());
    }
}
