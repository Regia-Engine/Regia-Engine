// SPDX-License-Identifier: MPL-2.0
//! Read-only contact manifolds and reusable batches (ADR-16159).
//!
//! Normals point from query to target. Separation is geometric, negative for penetration.
//! Meshes and height fields are surfaces: their contacts do not define a solid-volume depth.
//! Pair geometry uses the existing scalar narrow phase, with fresh caches for every pair.

use core::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use super::unified::{
    BodyQueryBackend, HitSource, OverlapQuery, QueryFilter, StaticQueryBackend, UnifiedQueryWorld,
};
use crate::contact::sim::{
    ContactBody, ContactShape, ContactSim, ENABLE_SPECULATIVE_POINTS, Manifold, has_pair_function, needs_flip,
};
use crate::geom::tri_source::TriangleSource;
use crate::linalg::Transform;
use crate::narrow::mesh_contact::{MeshContactCache, MeshMaterialMix, compute_mesh_manifolds};
use crate::narrow::triangle::{MESH_CONTACT_HULL_FACE, TriangleFeature};
use crate::narrow::vec_math::{
    SPECULATIVE_DISTANCE, inv_mul_transforms, mul_transforms, normalize, point_to_segment_distance,
    rotate_vector, segment_distance, transform_point,
};
use crate::{Material, Mode, Shape, TaskExecutor, Vec3};

/// Queries per task, independent of worker count.
pub const CONTACT_BATCH_CHUNK: usize = 16;
/// Maximum points in a contact manifold.
pub const MAX_CONTACT_POINTS: usize = 4;

/// A contact query could not be answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactQueryError {
    /// Query geometry is invalid or not convex (or a compound of convex shapes).
    InvalidShape,
    /// The pose or margin is invalid.
    InvalidInput,
    /// A selected backend does not implement contact queries.
    Unsupported,
}
impl core::fmt::Display for ContactQueryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidShape => "invalid or non-convex contact query shape",
            Self::InvalidInput => "invalid contact query pose or margin",
            Self::Unsupported => "backend does not implement contact queries",
        })
    }
}
impl std::error::Error for ContactQueryError {}

/// One geometric contact, without solver impulses.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ContactPoint {
    /// Midpoint of the two surface witnesses, world space.
    pub point: Vec3,
    /// Witness on the query surface.
    pub on_query: Vec3,
    /// Witness on the target surface.
    pub on_other: Vec3,
    /// Signed surface gap in meters.
    pub separation: f32,
    /// Narrow-phase feature identifier.
    pub feature_id: u32,
    /// Target mesh or height-field triangle, when present.
    pub triangle_index: Option<u32>,
}
impl ContactPoint {
    /// Penetration depth in meters, `max(-separation, 0)`.
    pub fn depth(&self) -> f32 {
        crate::float::det_max(-self.separation, 0.0)
    }
}

/// One manifold belonging to a stable body or static object.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactManifold {
    /// Target identifier namespace.
    pub source: HitSource,
    /// Stable target body or static identifier.
    pub stable_id: u64,
    /// Convex query part index (zero for a non-compound).
    pub query_part: u32,
    /// Target part index (zero for a non-compound).
    pub other_part: u32,
    /// Unit world normal from query to target.
    pub normal: Vec3,
    count: u8,
    points: [ContactPoint; MAX_CONTACT_POINTS],
}
impl ContactManifold {
    /// Points in narrow-phase order.
    pub fn points(&self) -> &[ContactPoint] {
        &self.points[..usize::from(self.count)]
    }
}

/// One borrowed shape, world pose and independent filter of a contact batch.
#[derive(Clone, Copy, Debug)]
pub struct ContactQuery<'a> {
    /// Convex shape or compound of convex shapes.
    pub shape: &'a Shape,
    /// World-space pose; quaternion squared length must be within `1e-4` of one.
    pub pose: Transform,
    /// This query's filter.
    pub filter: QueryFilter,
    /// Maximum positive separation to report, in `0..=0.02` meters.
    pub margin: f32,
}
impl<'a> ContactQuery<'a> {
    /// A query reporting touching and penetrating contacts only.
    pub const fn new(shape: &'a Shape, pose: Transform, filter: QueryFilter) -> Self {
        Self {
            shape,
            pose,
            filter,
            margin: 0.0,
        }
    }
    /// Validates the shape, pose and margin.
    pub fn validate(&self) -> Result<(), ContactQueryError> {
        fn convex(s: &Shape) -> bool {
            match s {
                Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_) => true,
                Shape::Compound(c) => c.children().iter().all(|c| convex(&c.shape)),
                _ => false,
            }
        }
        if !self.shape.is_valid() || !convex(self.shape) {
            return Err(ContactQueryError::InvalidShape);
        }
        let rotation_length_sq = self.pose.q.v.dot(self.pose.q.v) + self.pose.q.s * self.pose.q.s;
        if (rotation_length_sq - 1.0).abs() > 1.0e-4
            || !(OverlapQuery {
                shape: self.shape,
                transform: self.pose,
            })
            .is_valid()
            || !self.margin.is_finite()
            || !(0.0..=0.02).contains(&self.margin)
        {
            return Err(ContactQueryError::InvalidInput);
        }
        Ok(())
    }
}

/// Reusable narrow-phase working storage. No contact history affects subsequent calls.
#[derive(Default)]
pub struct ContactScratch {
    mesh_cache: MeshContactCache,
    manifolds: Vec<Manifold>,
}

/// A borrowed shape and world pose used by the shared pair adapter.
#[derive(Clone, Copy, Debug)]
pub struct PlacedShape<'a> {
    /// Geometry in local coordinates.
    pub shape: &'a Shape,
    /// World pose.
    pub pose: Transform,
}

fn body(xf: Transform) -> ContactBody {
    ContactBody {
        transform: xf,
        center: xf.p,
        local_center: Vec3::ZERO,
        max_extent: Vec3::ZERO,
        is_static: false,
        is_fast: false,
    }
}

#[derive(Clone, Copy)]
enum WitnessGeometry {
    Midpoint,
    ContainedSphere(Vec3, f32),
    MeshHull,
}

fn hull_mesh_point_is_on_query(point: &crate::contact::sim::ManifoldPoint) -> bool {
    let id = point.feature_id;
    // The open-boundary fallback packs the same triangle feature twice and stores a midpoint.
    let boundary_midpoint = id != 0 && id & 0xff00_ff00 == 0 && (id >> 16) & 0xff == id & 0xff;
    !boundary_midpoint
        && (point.mesh_flags & MESH_CONTACT_HULL_FACE != 0
            || point.triangle_feature == TriangleFeature::TriangleFace as u8
            || id == 0)
}

fn emit_manifolds(
    manifolds: &[Manifold],
    origin: Vec3,
    flip: bool,
    rest: f32,
    margin: f32,
    witness: WitnessGeometry,
    emit: &mut dyn FnMut(ContactManifold),
) {
    for m in manifolds {
        let normal = if flip { -m.normal } else { m.normal };
        let mut out = ContactManifold {
            source: HitSource::Static,
            stable_id: 0,
            query_part: 0,
            other_part: 0,
            normal,
            count: 0,
            points: [ContactPoint::default(); MAX_CONTACT_POINTS],
        };
        for p in m.points() {
            let separation = p.separation + rest;
            if separation > margin {
                continue;
            }
            let half = normal.scale(0.5 * separation);
            let point = match witness {
                // A contained sphere's surface and the signed gap determine the geometric midpoint.
                WitnessGeometry::ContainedSphere(center, radius) if separation < -radius => {
                    center - m.normal.scale(radius + 0.5 * separation)
                }
                WitnessGeometry::MeshHull if hull_mesh_point_is_on_query(p) => origin + p.anchor_a + half,
                _ => origin + p.anchor_a,
            };
            out.points[usize::from(out.count)] = ContactPoint {
                point,
                on_query: point - half,
                on_other: point + half,
                separation,
                feature_id: p.feature_id,
                triangle_index: u32::try_from(p.triangle_index).ok(),
            };
            out.count += 1;
        }
        if out.count != 0 {
            emit(out);
        }
    }
}

/// A deterministic normal perpendicular to the axes at a coincident closest point.
fn axis_normal(a: Vec3, b: Vec3) -> Vec3 {
    let a = normalize(a);
    let b = normalize(b);
    let crossed = normalize(a.cross(b));
    if crossed != Vec3::ZERO {
        return crossed;
    }
    let axis = if a != Vec3::ZERO { a } else { b };
    let projected = normalize(Vec3::Y - axis.scale(axis.y));
    if projected == Vec3::ZERO {
        Vec3::X
    } else {
        projected
    }
}

fn axis_contact(
    pose: Transform,
    points: (Vec3, Vec3),
    radii: (f32, f32),
    normal: Vec3,
    separation: f32,
    flip: bool,
) -> ContactManifold {
    let on_a = points.0 + normal.scale(radii.0);
    let on_b = points.1 - normal.scale(radii.1);
    let world_a = transform_point(pose, on_a);
    let world_b = transform_point(pose, on_b);
    let world_normal = rotate_vector(pose.q, normal);
    let mut result = ContactManifold {
        source: HitSource::Static,
        stable_id: 0,
        query_part: 0,
        other_part: 0,
        normal: if flip { -world_normal } else { world_normal },
        count: 1,
        points: [ContactPoint::default(); MAX_CONTACT_POINTS],
    };
    result.points[0] = ContactPoint {
        point: transform_point(pose, (on_a + on_b).scale(0.5)),
        on_query: if flip { world_b } else { world_a },
        on_other: if flip { world_a } else { world_b },
        separation,
        feature_id: 0,
        triangle_index: None,
    };
    result
}

/// Restores geometric contacts where the solver culls degenerate capsule axes.
fn capsule_query_fallback(
    a: PlacedShape<'_>,
    b: PlacedShape<'_>,
    margin: f32,
    flip: bool,
    empty: bool,
) -> Option<ContactManifold> {
    let Shape::Capsule(capsule_a) = a.shape else {
        return None;
    };
    let relative = inv_mul_transforms(a.pose, b.pose);
    let (point_a, point_b, radius_b, axis_b) = match b.shape {
        Shape::Sphere(sphere) => {
            let center = transform_point(relative, sphere.center);
            let closest = point_to_segment_distance(capsule_a.center1, capsule_a.center2, center);
            if (center - closest).length_squared() > 1000.0 * f32::MIN_POSITIVE {
                return None;
            }
            (closest, center, sphere.radius, Vec3::ZERO)
        }
        Shape::Capsule(capsule_b) if empty => {
            let b1 = transform_point(relative, capsule_b.center1);
            let b2 = transform_point(relative, capsule_b.center2);
            let closest = segment_distance(capsule_a.center1, capsule_a.center2, b1, b2);
            (closest.point1, closest.point2, capsule_b.radius, b2 - b1)
        }
        _ => return None,
    };
    let offset = point_b - point_a;
    let distance = crate::linalg::sqrt(offset.length_squared());
    let separation = distance - (capsule_a.radius + radius_b);
    if separation > margin {
        return None;
    }
    let normal = if distance > 0.0 {
        offset.scale(1.0 / distance)
    } else {
        axis_normal(capsule_a.center2 - capsule_a.center1, axis_b)
    };
    Some(axis_contact(
        a.pose,
        (point_a, point_b),
        (capsule_a.radius, radius_b),
        normal,
        separation,
        flip,
    ))
}

/// Emits geometric manifolds for one pair, recursively expanding compound children.
///
/// Target ids are left zero for the caller to attach. Uses the solver's scalar pair functions;
/// caches start empty on every invocation and mesh buffer capacities survive in `scratch`.
/// Unsupported pairs emit no manifolds; validate query shapes with [`ContactQuery::validate`].
pub fn visit_pair_contacts(
    query: PlacedShape<'_>,
    target: PlacedShape<'_>,
    margin: f32,
    scratch: &mut ContactScratch,
    emit: &mut dyn FnMut(ContactManifold),
) {
    if let Shape::Compound(c) = query.shape {
        for (i, child) in c.children().iter().enumerate() {
            visit_pair_contacts(
                PlacedShape {
                    shape: &child.shape,
                    pose: mul_transforms(query.pose, child.transform),
                },
                target,
                margin,
                scratch,
                &mut |mut m| {
                    m.query_part = i as u32;
                    emit(m);
                },
            );
        }
        return;
    }
    if let Shape::Compound(c) = target.shape {
        for (i, child) in c.children().iter().enumerate() {
            visit_pair_contacts(
                query,
                PlacedShape {
                    shape: &child.shape,
                    pose: mul_transforms(target.pose, child.transform),
                },
                margin,
                scratch,
                &mut |mut m| {
                    m.other_part = i as u32;
                    emit(m);
                },
            );
        }
        return;
    }
    let flip = needs_flip(query.shape, target.shape);
    let (a, b) = if flip { (target, query) } else { (query, target) };
    if !has_pair_function(a.shape.kind(), b.shape.kind()) {
        return;
    }
    let source: Option<&dyn TriangleSource> = match a.shape {
        Shape::Mesh(m) => Some(m),
        Shape::HeightField(h) => Some(h),
        _ => None,
    };
    if let Some(source) = source {
        visit_triangle_contacts(b, source, a.pose, margin, scratch, &mut |mut m| {
            if !flip {
                m.normal = -m.normal;
                for p in &mut m.points[..usize::from(m.count)] {
                    core::mem::swap(&mut p.on_query, &mut p.on_other);
                }
            }
            emit(m);
        });
    } else {
        let mut sim = ContactSim::new(true, false);
        sim.update_with_local_transforms(
            ContactShape {
                shape: a.shape,
                material: Material::default(),
                enable_hit_events: false,
            },
            &body(a.pose),
            None,
            ContactShape {
                shape: b.shape,
                material: Material::default(),
                enable_hit_events: false,
            },
            &body(b.pose),
            None,
        );
        if let Some(manifold) = capsule_query_fallback(a, b, margin, flip, sim.manifolds().is_empty()) {
            emit(manifold);
            return;
        }
        let witness = match (a.shape, b.shape) {
            (Shape::Hull(_), Shape::Sphere(sphere)) => {
                WitnessGeometry::ContainedSphere(transform_point(b.pose, sphere.center), sphere.radius)
            }
            _ => WitnessGeometry::Midpoint,
        };
        emit_manifolds(sim.manifolds(), a.pose.p, flip, 0.0, margin, witness, emit);
    }
}

/// Emits contacts from a convex query to a triangle source, with no cached pair history.
pub fn visit_triangle_contacts(
    query: PlacedShape<'_>,
    source: &dyn TriangleSource,
    source_pose: Transform,
    margin: f32,
    scratch: &mut ContactScratch,
    emit: &mut dyn FnMut(ContactManifold),
) {
    if let Shape::Compound(c) = query.shape {
        for (i, child) in c.children().iter().enumerate() {
            visit_triangle_contacts(
                PlacedShape {
                    shape: &child.shape,
                    pose: mul_transforms(query.pose, child.transform),
                },
                source,
                source_pose,
                margin,
                scratch,
                &mut |mut m| {
                    m.query_part = i as u32;
                    emit(m);
                },
            );
        }
        return;
    }
    scratch.mesh_cache.query_pose = None;
    scratch.mesh_cache.triangle_cache.clear();
    scratch.manifolds.clear();
    compute_mesh_manifolds(
        source,
        Material::default(),
        source_pose,
        query.shape,
        Material::default(),
        query.pose,
        query.shape.compute_aabb(query.pose).inflate(SPECULATIVE_DISTANCE),
        ENABLE_SPECULATIVE_POINTS,
        false,
        &mut scratch.mesh_cache,
        &mut scratch.manifolds,
        &mut MeshMaterialMix::default(),
    );
    emit_manifolds(
        &scratch.manifolds,
        source_pose.p,
        true,
        crate::constants::MESH_REST_OFFSET,
        margin,
        if matches!(query.shape, Shape::Hull(_)) {
            WitnessGeometry::MeshHull
        } else {
            WitnessGeometry::Midpoint
        },
        emit,
    );
}

/// Appends contacts to `out`, attaching the target's stable identity.
pub fn append_shape_contacts(
    query: &ContactQuery<'_>,
    target: PlacedShape<'_>,
    source: HitSource,
    stable_id: u64,
    scratch: &mut ContactScratch,
    out: &mut Vec<ContactManifold>,
) {
    let q_bounds = query.shape.compute_aabb(query.pose).inflate(query.margin);
    let t_bounds = target.shape.compute_aabb(target.pose);
    if !crate::geom::tri_source::test_bounds_overlap(
        q_bounds.lower,
        q_bounds.upper,
        t_bounds.lower,
        t_bounds.upper,
    ) {
        return;
    }
    visit_pair_contacts(
        PlacedShape {
            shape: query.shape,
            pose: query.pose,
        },
        target,
        query.margin,
        scratch,
        &mut |mut m| {
            m.source = source;
            m.stable_id = stable_id;
            out.push(m);
        },
    );
}

#[derive(Default)]
struct Chunk {
    contacts: Vec<ContactManifold>,
    ranges: Vec<Result<Range<usize>, ContactQueryError>>,
    scratch: ContactScratch,
}
/// Reusable per-query ranges into one contact array, plus retained task working storage.
///
/// Warm up with the largest expected workload and worker pool. Storage grows when the query or
/// contact high-water mark grows; unchanged workloads allocate no query storage after warm-up.
/// Executors are responsible for their own scheduling allocations.
#[derive(Default)]
pub struct ContactBatch {
    contacts: Vec<ContactManifold>,
    ranges: Vec<Result<Range<usize>, ContactQueryError>>,
    chunks: Vec<Mutex<Chunk>>,
}
impl ContactBatch {
    /// All successful contacts, in input query order.
    pub fn contacts(&self) -> &[ContactManifold] {
        &self.contacts
    }
    /// Ranges (or errors) in input query order.
    pub fn ranges(&self) -> &[Result<Range<usize>, ContactQueryError>] {
        &self.ranges
    }
    /// One query's contacts; `None` means the index is outside this batch.
    pub fn query(&self, index: usize) -> Option<Result<&[ContactManifold], ContactQueryError>> {
        self.ranges
            .get(index)
            .map(|r| r.as_ref().map(|r| &self.contacts[r.clone()]).map_err(|e| *e))
    }
}
impl<S: StaticQueryBackend + ?Sized, B: BodyQueryBackend + ?Sized> UnifiedQueryWorld<'_, S, B> {
    /// Replaces `out` with one query's contacts in stable source/id/part order.
    ///
    /// # Errors
    /// Invalid inputs or an unsupported selected backend. On error `out` is empty.
    pub fn overlap_contacts_into(
        &self,
        query: &ContactQuery<'_>,
        mode: Mode,
        out: &mut Vec<ContactManifold>,
        scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        let _span = tracing::trace_span!("core.overlap_contacts").entered();
        out.clear();
        query.validate()?;
        if query.filter.include_statics
            && let Err(e) = self.statics().overlap_contacts(query, mode, out, scratch)
        {
            out.clear();
            return Err(e);
        }
        if query.filter.include_bodies
            && let Err(e) = self.bodies().overlap_contacts(query, mode, out, scratch)
        {
            out.clear();
            return Err(e);
        }
        sort_contacts(out);
        Ok(())
    }
    /// Replaces a reusable batch on the calling thread.
    pub fn overlap_contacts_batch_into(
        &self,
        queries: &[ContactQuery<'_>],
        mode: Mode,
        out: &mut ContactBatch,
    ) {
        self.overlap_contacts_batch_with_executor(queries, mode, &crate::SerialExecutor, out);
    }
    /// Executes fixed chunks on `executor`, then merges in query index order.
    ///
    /// Results match single calls bit for bit. Filters must be pure. Saved world state and
    /// capture streams are unchanged. Scheduling allocations belong to the executor.
    pub fn overlap_contacts_batch_with_executor(
        &self,
        queries: &[ContactQuery<'_>],
        mode: Mode,
        executor: &dyn TaskExecutor,
        out: &mut ContactBatch,
    ) {
        out.run(queries.len(), executor, &|index, contacts, scratch| {
            let query = &queries[index];
            query.validate()?;
            if query.filter.include_statics {
                self.statics().overlap_contacts(query, mode, contacts, scratch)?;
            }
            if query.filter.include_bodies {
                self.bodies().overlap_contacts(query, mode, contacts, scratch)?;
            }
            Ok(())
        });
    }
}

/// Stable, allocation-free ordering by source, identifier and parts.
pub fn sort_contacts(contacts: &mut [ContactManifold]) {
    for i in 1..contacts.len() {
        let m = contacts[i];
        let key = (m.source, m.stable_id, m.query_part, m.other_part);
        let mut j = i;
        while j > 0 {
            let before = &contacts[j - 1];
            if (
                before.source,
                before.stable_id,
                before.query_part,
                before.other_part,
            ) <= key
            {
                break;
            }
            contacts[j] = *before;
            j -= 1;
        }
        contacts[j] = m;
    }
}

/// An adapter that appends one indexed query answer using caller-owned scratch.
pub type ContactQueryRunner<'a> = dyn Fn(usize, &mut Vec<ContactManifold>, &mut ContactScratch) -> Result<(), ContactQueryError>
    + Sync
    + 'a;

impl ContactBatch {
    /// Runs an adapter's indexed queries using this batch's retained storage.
    ///
    /// `one` appends one answer to its output and may reuse the supplied narrow-phase scratch.
    /// Errors discard that query's partial answer. Chunks and merge order are identical for
    /// every executor. This also lets ECS adapters share the core batching implementation.
    pub fn run(&mut self, query_count: usize, executor: &dyn TaskExecutor, one: &ContactQueryRunner<'_>) {
        let _span = tracing::trace_span!("core.overlap_contacts_batch", count = query_count).entered();
        let count = query_count.div_ceil(CONTACT_BATCH_CHUNK);
        self.chunks
            .resize_with(count.max(self.chunks.len()), Mutex::default);
        let chunks = &self.chunks[..count];
        let next = AtomicUsize::new(0);
        if count != 0 {
            executor.run_workers(executor.max_concurrency().max(1).min(count), &|_| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(slot) = chunks.get(i) else {
                    break;
                };
                let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
                let Chunk {
                    contacts,
                    ranges,
                    scratch,
                } = &mut *slot;
                contacts.clear();
                ranges.clear();
                for index in i * CONTACT_BATCH_CHUNK..((i + 1) * CONTACT_BATCH_CHUNK).min(query_count) {
                    let start = contacts.len();
                    let result = one(index, contacts, scratch).map(|()| {
                        sort_contacts(&mut contacts[start..]);
                        start..contacts.len()
                    });
                    if result.is_err() {
                        contacts.truncate(start);
                    }
                    ranges.push(result);
                }
            });
        }
        self.contacts.clear();
        self.ranges.clear();
        for slot in chunks {
            let slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            let base = self.contacts.len();
            self.contacts.extend_from_slice(&slot.contacts);
            self.ranges.extend(
                slot.ranges
                    .iter()
                    .map(|r| r.as_ref().map(|r| base + r.start..base + r.end).map_err(|e| *e)),
            );
        }
    }
}
