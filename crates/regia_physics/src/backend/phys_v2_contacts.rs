// SPDX-License-Identifier: MPL-2.0
//! Geometry-only contact queries on the `phys_v2` core narrow phase (ADR-16082).
//!
//! The broad phase is the lazy [`CoreQueryIndex`] the other queries use. The narrow phase is the
//! core's `ContactSim`, the same manifold code the solver runs, called with a fresh contact per
//! pair so a result never depends on cached warm-start state, call order or worker partition.
//! Collider geometry is converted to core shapes once per collider (the conversion the step uses,
//! so a height field becomes the same triangle mesh) and cached in the query index.
//!
//! Each batch runs in two phases: a serial phase walks the broad phase, applies the query filter
//! (whose entity predicate is not `Sync`) and fills the geometry cache; a parallel phase runs the
//! narrow phase per query over owned, `Sync` inputs and returns results in input order.

use std::collections::{BTreeSet, HashMap};

use rapier3d::geometry::{Collider, ColliderHandle, ColliderSet, SharedShape};
use rapier3d::math::{Pose, Vector};
use rapier3d::parry::query::ShapeCastOptions;
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_phys_core::Shape;
use regia_phys_core::linalg::{Aabb as CoreAabb, Transform};
use regia_phys_core::query::contacts::{self as core_contacts, ContactScratch, PlacedShape};

use super::QueryScope;
use super::phys_v2::{ckey, collider_geometry, ct, pose_point};
use super::phys_v2_query::{
    CoreQueryIndex, core_vec, filter_candidate, finite_tree_distance, rapier_aabb_to_core, scope_groups,
    unpack_collider, with_query_index_mut, with_query_index_split,
};
use crate::components::{ColliderHandle as Cid, ColliderShape};
use crate::contact_manifold::{
    ContactManifold, ContactPoint, ContactQueryError, PoseParts, ReportedContact, SignedDistance,
    SweepContact,
};
use crate::convert::{from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::step::{shape_axis_rotation, shape_to_shared_shape};
use crate::world::PhysicsWorld;
use regia_core::math::det::quat_rotate;

/// One collider's core shapes in its own frame, with the key that detects a shape edit.
struct CachedGeometry {
    /// Shape allocation address, shape type and local AABB bits: the same identity the step
    /// uses to detect an in-place shape replacement.
    key: [u64; 4],
    parts: Vec<Shape>,
}

/// Per-collider core shapes for the contact queries, owned by the query index.
#[derive(Default)]
pub(crate) struct GeometryCache {
    entries: HashMap<ColliderHandle, CachedGeometry>,
}

/// A clone starts empty: every entry is rebuilt on first use from the collider it describes, so
/// a query index copied on write (a shared index detached by `Arc::make_mut`) does not copy
/// every collider's shapes.
impl Clone for GeometryCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl GeometryCache {
    /// Drops every cached shape.
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    /// Drops the shapes of a removed collider.
    pub(super) fn remove(&mut self, handle: ColliderHandle) {
        self.entries.remove(&handle);
    }

    /// Builds or refreshes the shapes of `handle`.
    fn ensure(&mut self, handle: ColliderHandle, co: &Collider) {
        let key = geometry_key(co);
        if self.entries.get(&handle).is_some_and(|e| e.key == key) {
            return;
        }
        let mut parts = Vec::new();
        if !collider_geometry(co.shape(), &Pose::IDENTITY, &mut parts) {
            parts.clear();
        }
        self.entries.insert(handle, CachedGeometry { key, parts });
    }

    /// The cached shapes of `handle` (empty when unsupported or not cached).
    fn parts(&self, handle: ColliderHandle) -> &[Shape] {
        self.entries.get(&handle).map_or(&[], |e| e.parts.as_slice())
    }
}

fn geometry_key(co: &Collider) -> [u64; 4] {
    let shape = co.shape();
    let identity = std::sync::Arc::as_ptr(&co.shared_shape().0).cast::<()>().addr() as u64;
    let aabb = shape.compute_local_aabb();
    let bits = |a: f32, b: f32| (u64::from(a.to_bits()) << 32) | u64::from(b.to_bits());
    [
        identity ^ ((shape.shape_type() as u64) << 56),
        bits(aabb.mins.x, aabb.mins.y),
        bits(aabb.mins.z, aabb.maxs.x),
        bits(aabb.maxs.y, aabb.maxs.z),
    ]
}

/// A validated query shape: its convex core parts in its own frame and its parry shape.
struct QueryShape {
    parts: Vec<Shape>,
    xf: Transform,
    shared: SharedShape,
    rapier_pose: Pose,
    aabb: CoreAabb,
}

fn build_query(shape: &ColliderShape, pose: PoseParts) -> Result<QueryShape, ContactQueryError> {
    let shared = shape_to_shared_shape(shape).ok_or(ContactQueryError::InvalidShape)?;
    let axis = shape_axis_rotation(shape);
    let mut parts = Vec::new();
    let built = match shape {
        // A box hull is built from its six planes directly; the triangle route merges twelve
        // triangles into faces on every query. A box has no axis rotation.
        ColliderShape::Box { half_extents } => {
            parts.push(Shape::cuboid(half_extents.x, half_extents.y, half_extents.z));
            true
        }
        _ => collider_geometry(&*shared, &to_rapier_pose(Vec3::ZERO, axis), &mut parts),
    };
    let convex = built
        && !parts.is_empty()
        && parts
            .iter()
            .all(|p| matches!(p, Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_)));
    if !convex {
        return Err(ContactQueryError::InvalidShape);
    }
    let rapier_pose = to_rapier_pose(pose.0, pose.1 * axis);
    let xf = ct(&to_rapier_pose(pose.0, pose.1));
    let aabb = rapier_aabb_to_core(shared.compute_aabb(&rapier_pose));
    Ok(QueryShape {
        parts,
        xf,
        shared,
        rapier_pose,
        aabb,
    })
}

/// A collider that passed the broad phase and the filter.
struct Candidate {
    /// The collider whose shape is tested (a complex twin, or the collider itself).
    handle: ColliderHandle,
    /// The reported collider and entity.
    owner: Cid,
    entity: Entity,
    pose: Pose,
    shape: SharedShape,
}

#[inline]
fn glam(v: regia_phys_core::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

fn inflate(aabb: CoreAabb, by: f32) -> CoreAabb {
    let e = regia_phys_core::Vec3::new(by, by, by);
    CoreAabb {
        lower: aabb.lower - e,
        upper: aabb.upper + e,
    }
}

fn mapped_manifold(
    m: core_contacts::ContactManifold,
    collider: Cid,
    entity: Entity,
    qi: u32,
    oi: u32,
) -> ContactManifold {
    let mut out = ContactManifold::new(
        collider,
        entity,
        qi + m.query_part,
        oi + m.other_part,
        glam(m.normal),
    );
    for p in m.points() {
        out.push(ContactPoint {
            point: glam(p.point),
            on_query: glam(p.on_query),
            on_other: glam(p.on_other),
            separation: p.separation,
            feature_id: p.feature_id,
            triangle_index: p.triangle_index,
        });
    }
    out
}

/// Runs the shared core adapter and attaches facade collider and entity identities.
#[allow(clippy::too_many_arguments)] // ADR-16082: one pair's shapes, poses and report ids.
fn collide_parts(
    q_parts: &[Shape],
    xf_q: Transform,
    o_parts: &[Shape],
    xf_o: Transform,
    margin: f32,
    collider: Cid,
    entity: Entity,
    out: &mut Vec<ContactManifold>,
) {
    let mut scratch = ContactScratch::default();
    for (qi, q) in q_parts.iter().enumerate() {
        for (oi, o) in o_parts.iter().enumerate() {
            core_contacts::visit_pair_contacts(
                PlacedShape { shape: q, pose: xf_q },
                PlacedShape { shape: o, pose: xf_o },
                margin,
                &mut scratch,
                &mut |m| out.push(mapped_manifold(m, collider, entity, qi as u32, oi as u32)),
            );
        }
    }
}

/// Filters broad-phase `handles` into candidates, filling the geometry cache.
#[allow(clippy::too_many_arguments)] // ADR-16082: the filter inputs of one broad-phase pass.
fn admit(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    index: &mut CoreQueryIndex,
    colliders: &ColliderSet,
    handles: &mut Vec<ColliderHandle>,
    skip_parent: Option<Option<rapier3d::dynamics::RigidBodyHandle>>,
    skip_handle: Option<ColliderHandle>,
    out: &mut Vec<Candidate>,
) {
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    handles.sort_unstable_by_key(|&h| ckey(h));
    handles.dedup();
    for &handle in handles.iter() {
        if Some(handle) == skip_handle {
            continue;
        }
        let Some(co) = colliders.get(handle) else {
            continue;
        };
        if let Some(Some(parent)) = skip_parent
            && co.parent() == Some(parent)
        {
            continue;
        }
        let Some((owner, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
        else {
            continue;
        };
        if skip_handle == Some(owner) {
            continue;
        }
        let Some(pose) = index.pose_of(handle) else {
            continue;
        };
        index.geometry.ensure(handle, co);
        out.push(Candidate {
            handle,
            owner: Cid::from_rapier(owner),
            entity,
            pose,
            shape: co.shared_shape().clone(),
        });
    }
}

/// Splits `work` into tasks of `chunk` items on the compute pool (inline for one task) and
/// concatenates the results in input order.
fn run_chunks<T: Sync, R: Send + 'static>(
    work: &[T],
    chunk: usize,
    f: impl Fn(&T) -> R + Send + Sync,
) -> Vec<R> {
    if chunk >= work.len() {
        return work.iter().map(&f).collect();
    }
    regia_core::tasks::par_chunks(work, chunk, |_, items| items.iter().map(&f).collect::<Vec<R>>())
        .into_iter()
        .flatten()
        .collect()
}

type QueryWork = Result<(QueryShape, Vec<Candidate>), ContactQueryError>;

/// Validates and builds every query shape on the compute pool, in input order. The broad phase
/// and the filter stay serial (the entity predicate is not `Sync`); shape building does not need
/// them.
fn build_queries(
    inputs: &[Option<(&ColliderShape, PoseParts)>],
    chunk: usize,
) -> Vec<Result<QueryShape, ContactQueryError>> {
    let _span = tracing::trace_span!("phys_v2.contact_build", n = inputs.len()).entered();
    run_chunks(inputs, chunk, |&input| {
        let (shape, pose) = input.ok_or(ContactQueryError::InvalidInput)?;
        build_query(shape, pose)
    })
}

fn broad_overlap(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    index: &mut CoreQueryIndex,
    colliders: &ColliderSet,
    query: Result<QueryShape, ContactQueryError>,
    inflate_by: f32,
    handles: &mut Vec<ColliderHandle>,
) -> QueryWork {
    let query = query?;
    handles.clear();
    index
        .tree
        .query(inflate(query.aabb, inflate_by), u64::MAX, false, |_, packed| {
            handles.push(unpack_collider(packed));
            true
        });
    let mut candidates = Vec::new();
    admit(
        physics,
        scope,
        index,
        colliders,
        handles,
        None,
        None,
        &mut candidates,
    );
    Ok((query, candidates))
}

#[derive(Default)]
struct CachedQuery {
    geometry: Option<(ColliderShape, Result<QueryShape, ContactQueryError>)>,
    valid_pose: bool,
    candidates: Vec<Candidate>,
}

/// Retained geometry conversions and serial broad-phase working storage.
#[derive(Default)]
pub(crate) struct BatchWork {
    queries: Vec<CachedQuery>,
    handles: Vec<ColliderHandle>,
}

fn core_error(e: ContactQueryError) -> core_contacts::ContactQueryError {
    match e {
        ContactQueryError::InvalidShape => core_contacts::ContactQueryError::InvalidShape,
        ContactQueryError::InvalidInput => core_contacts::ContactQueryError::InvalidInput,
        _ => core_contacts::ContactQueryError::Unsupported,
    }
}
fn facade_error(e: core_contacts::ContactQueryError) -> ContactQueryError {
    match e {
        core_contacts::ContactQueryError::InvalidShape => ContactQueryError::InvalidShape,
        core_contacts::ContactQueryError::InvalidInput => ContactQueryError::InvalidInput,
        core_contacts::ContactQueryError::Unsupported => ContactQueryError::Unsupported,
    }
}

/// Per-query-filter batch using the shared core scheduler and pair adapter.
pub(crate) fn overlap_reusable(
    queries: &crate::queries::WorldQueries<'_>,
    inputs: &[crate::contact_manifold::ContactBatchQuery<'_>],
    margin: f32,
    executor: &dyn regia_phys_core::TaskExecutor,
    out: &mut crate::contact_manifold::ContactBatch,
) {
    overlap_reusable_impl(queries, inputs, None, margin, executor, out);
}

/// Compatibility batch with one shared filter.
pub(crate) fn overlap_reusable_shared(
    queries: &crate::queries::WorldQueries<'_>,
    inputs: &[crate::contact_manifold::ContactBatchQuery<'_>],
    filter: &crate::queries::QueryFilter<'_>,
    margin: f32,
    executor: &dyn regia_phys_core::TaskExecutor,
    out: &mut crate::contact_manifold::ContactBatch,
) {
    overlap_reusable_impl(queries, inputs, Some(filter), margin, executor, out);
}

fn overlap_reusable_impl(
    queries: &crate::queries::WorldQueries<'_>,
    inputs: &[crate::contact_manifold::ContactBatchQuery<'_>],
    shared: Option<&crate::queries::QueryFilter<'_>>,
    margin: f32,
    executor: &dyn regia_phys_core::TaskExecutor,
    out: &mut crate::contact_manifold::ContactBatch,
) {
    let physics = queries.world;
    let work = &mut out.work;
    work.queries
        .resize_with(inputs.len().max(work.queries.len()), CachedQuery::default);
    with_query_index_split(
        physics,
        |index, colliders| {
            for (cached, input) in work.queries.iter_mut().zip(inputs) {
                cached.candidates.clear();
                cached.valid_pose = super::super::contact_manifold::valid_transform(&input.pose);
                if !cached.valid_pose {
                    continue;
                }
                if cached
                    .geometry
                    .as_ref()
                    .is_none_or(|(shape, _)| shape != input.shape)
                {
                    cached.geometry = Some((
                        input.shape.clone(),
                        build_query(input.shape, (input.pose.translation, input.pose.rotation)),
                    ));
                }
                let Some((_, Ok(query))) = &mut cached.geometry else {
                    continue;
                };
                query.xf = ct(&to_rapier_pose(input.pose.translation, input.pose.rotation));
                query.rapier_pose = to_rapier_pose(
                    input.pose.translation,
                    input.pose.rotation * shape_axis_rotation(input.shape),
                );
                query.aabb = rapier_aabb_to_core(query.shared.compute_aabb(&query.rapier_pose));
                work.handles.clear();
                index
                    .tree
                    .query(inflate(query.aabb, margin), u64::MAX, false, |_, packed| {
                        work.handles.push(unpack_collider(packed));
                        true
                    });
                queries.with_scope(shared.unwrap_or(&input.filter), |scope| {
                    admit(
                        physics,
                        scope,
                        index,
                        colliders,
                        &mut work.handles,
                        None,
                        None,
                        &mut cached.candidates,
                    );
                });
            }
            &work.queries
        },
        |index, work| {
            let geometry = &index.geometry;
            out.core.run(inputs.len(), executor, &|i, contacts, scratch| {
                let cached = &work[i];
                if !cached.valid_pose {
                    return Err(core_contacts::ContactQueryError::InvalidInput);
                }
                let query = match &cached.geometry {
                    Some((_, Ok(q))) => q,
                    Some((_, Err(e))) => return Err(core_error(*e)),
                    None => return Err(core_contacts::ContactQueryError::InvalidShape),
                };
                for c in &cached.candidates {
                    for (qi, q) in query.parts.iter().enumerate() {
                        for (oi, o) in geometry.parts(c.handle).iter().enumerate() {
                            core_contacts::visit_pair_contacts(
                                PlacedShape {
                                    shape: q,
                                    pose: query.xf,
                                },
                                PlacedShape {
                                    shape: o,
                                    pose: ct(&c.pose),
                                },
                                margin,
                                scratch,
                                &mut |mut m| {
                                    m.source = regia_phys_core::query::unified::HitSource::Body;
                                    m.stable_id =
                                        (u64::from(c.owner.raw) << 32) | u64::from(c.owner.generation);
                                    m.query_part += qi as u32;
                                    m.other_part += oi as u32;
                                    contacts.push(m);
                                },
                            );
                        }
                    }
                }
                Ok(())
            });
        },
    );
    out.contacts.clear();
    out.ranges.clear();
    for m in out.core.contacts() {
        let collider = Cid {
            raw: (m.stable_id >> 32) as u32,
            generation: m.stable_id as u32,
        };
        if let Some(entity) = physics.entity_of(collider) {
            out.contacts.push(mapped_manifold(*m, collider, entity, 0, 0));
        }
    }
    out.ranges
        .extend(out.core.ranges().iter().map(|r| r.clone().map_err(facade_error)));
}

/// The manifolds of the collider `handle` (its own shapes at its pose) against every other
/// collider not on its body.
pub(crate) fn collider_contacts(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    handle: ColliderHandle,
    margin: f32,
) -> Result<Vec<ContactManifold>, ContactQueryError> {
    with_query_index_mut(physics, |index, colliders| {
        let co = colliders.get(handle).ok_or(ContactQueryError::UnknownEntity)?;
        let pose = index.pose_of(handle).ok_or(ContactQueryError::UnknownEntity)?;
        let aabb = index.aabb_of(handle).ok_or(ContactQueryError::UnknownEntity)?;
        index.geometry.ensure(handle, co);
        let mut handles = Vec::new();
        index
            .tree
            .query(inflate(aabb, margin), u64::MAX, false, |_, packed| {
                handles.push(unpack_collider(packed));
                true
            });
        let mut candidates = Vec::new();
        admit(
            physics,
            scope,
            index,
            colliders,
            &mut handles,
            Some(co.parent()),
            Some(handle),
            &mut candidates,
        );
        let xf_q = ct(&pose);
        let q_parts = index.geometry.parts(handle);
        let mut out = Vec::new();
        for c in &candidates {
            collide_parts(
                q_parts,
                xf_q,
                index.geometry.parts(c.handle),
                ct(&c.pose),
                margin,
                c.owner,
                c.entity,
                &mut out,
            );
        }
        Ok(out)
    })
}

/// Batch sweep with manifolds at impact: one result per input, in input order.
pub(crate) fn sweep_batch(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    inputs: &[Option<(&ColliderShape, PoseParts, Vec3, f32)>],
    all_hits: bool,
    margin: f32,
    chunk: usize,
) -> Vec<Result<Vec<SweepContact>, ContactQueryError>> {
    type SweepWork = Result<(QueryShape, Vec3, f32, Vec<Candidate>), ContactQueryError>;
    type SweepBuilt = Result<(QueryShape, PoseParts, Vec3, f32), ContactQueryError>;
    let built: Vec<SweepBuilt> = {
        let _span = tracing::trace_span!("phys_v2.sweep_build", n = inputs.len()).entered();
        run_chunks(inputs, chunk, |&input| {
            let (shape, pose, dir, max_distance) = input.ok_or(ContactQueryError::InvalidInput)?;
            Ok((build_query(shape, pose)?, pose, dir, max_distance))
        })
    };
    // The narrow phase fans out over the task pool, so it runs after the index lock is released.
    with_query_index_split(
        physics,
        |index, colliders| {
            let mut handles = Vec::new();
            let work: Vec<SweepWork> = built
                .into_iter()
                .map(|item| {
                    let (query, pose, dir, max_distance) = item?;
                    handles.clear();
                    let tree_dist = finite_tree_distance(&index.tree, core_vec(pose.0), max_distance);
                    let cast = regia_phys_core::aabb_tree::BoxCastInput {
                        aabb: query.aabb,
                        translation: core_vec(dir),
                        max_fraction: tree_dist,
                    };
                    index.tree.box_cast(&cast, u64::MAX, false, |_, _, packed| {
                        handles.push(unpack_collider(packed));
                        -1.0
                    });
                    let mut candidates = Vec::new();
                    admit(
                        physics,
                        scope,
                        index,
                        colliders,
                        &mut handles,
                        None,
                        None,
                        &mut candidates,
                    );
                    Ok((query, dir, max_distance, candidates))
                })
                .collect();
            work
        },
        |index, work| {
            let geometry = &index.geometry;
            let _span = tracing::trace_span!("phys_v2.sweep_narrow", n = work.len()).entered();
            run_chunks(&work, chunk, |item| {
                let (query, dir, max_distance, candidates) = item.as_ref().map_err(|e| *e)?;
                let velocity = to_rapier_vec3(*dir);
                let options = ShapeCastOptions {
                    max_time_of_impact: *max_distance,
                    target_distance: 0.0,
                    stop_at_penetration: true,
                    compute_impact_geometry_on_penetration: true,
                };
                let mut hits: Vec<(f32, usize, rapier3d::parry::query::ShapeCastHit)> = Vec::new();
                for (i, c) in candidates.iter().enumerate() {
                    let Ok(Some(hit)) = rapier3d::parry::query::cast_shapes(
                        &c.pose,
                        Vector::ZERO,
                        &*c.shape,
                        &query.rapier_pose,
                        velocity,
                        &*query.shared,
                        options,
                    ) else {
                        continue;
                    };
                    if hit.time_of_impact.is_finite() {
                        hits.push((hit.time_of_impact, i, hit));
                    }
                }
                hits.sort_by(|a, b| {
                    a.0.total_cmp(&b.0)
                        .then_with(|| ckey(candidates[a.1].handle).cmp(&ckey(candidates[b.1].handle)))
                });
                if !all_hits {
                    hits.truncate(1);
                }
                let mut out = Vec::with_capacity(hits.len());
                for (toi, i, hit) in hits {
                    let c = &candidates[i];
                    let mut moved = query.rapier_pose;
                    moved.translation += velocity * toi;
                    let mut xf_q = query.xf;
                    xf_q.p += core_vec(*dir * toi);
                    let normal =
                        -from_rapier_vec3(quat_rotate(c.pose.rotation, hit.normal1)).normalize_or_zero();
                    let mut manifolds = Vec::new();
                    collide_parts(
                        &query.parts,
                        xf_q,
                        geometry.parts(c.handle),
                        ct(&c.pose),
                        margin,
                        c.owner,
                        c.entity,
                        &mut manifolds,
                    );
                    out.push(SweepContact {
                        collider: c.owner,
                        entity: c.entity,
                        toi,
                        normal,
                        on_query: from_rapier_vec3(pose_point(&moved, hit.witness2)),
                        on_other: from_rapier_vec3(pose_point(&c.pose, hit.witness1)),
                        manifolds,
                    });
                }
                Ok(out)
            })
        },
    )
}

/// Batch signed distance: one result per input, in input order, each sorted by collider handle.
pub(crate) fn distance_batch(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    inputs: &[Option<(&ColliderShape, PoseParts)>],
    max_distance: f32,
    chunk: usize,
) -> Vec<Result<Vec<SignedDistance>, ContactQueryError>> {
    let queries = build_queries(inputs, chunk);
    // The narrow phase fans out over the task pool, so it runs after the index lock is released.
    with_query_index_split(
        physics,
        |index, colliders| {
            let mut handles = Vec::new();
            let work: Vec<QueryWork> = queries
                .into_iter()
                .map(|query| {
                    broad_overlap(
                        physics,
                        scope,
                        index,
                        colliders,
                        query,
                        max_distance,
                        &mut handles,
                    )
                })
                .collect();
            work
        },
        |_, work| {
            let _span = tracing::trace_span!("phys_v2.distance_narrow", n = work.len()).entered();
            run_chunks(&work, chunk, |item| {
                let (query, candidates) = item.as_ref().map_err(|e| *e)?;
                let mut out: Vec<SignedDistance> = Vec::new();
                for c in candidates {
                    let Ok(Some(contact)) = rapier3d::parry::query::contact(
                        &query.rapier_pose,
                        &*query.shared,
                        &c.pose,
                        &*c.shape,
                        max_distance,
                    ) else {
                        continue;
                    };
                    if !contact.dist.is_finite() || contact.dist > max_distance {
                        continue;
                    }
                    out.push(SignedDistance {
                        collider: c.owner,
                        entity: c.entity,
                        distance: contact.dist,
                        normal: from_rapier_vec3(contact.normal1).normalize_or_zero(),
                        on_query: from_rapier_vec3(contact.point1),
                        on_other: from_rapier_vec3(contact.point2),
                    });
                }
                // A complex twin and its owner report once, at the nearer distance.
                out.sort_by(|a, b| {
                    (a.collider.raw, a.collider.generation)
                        .cmp(&(b.collider.raw, b.collider.generation))
                        .then(a.distance.total_cmp(&b.distance))
                });
                out.dedup_by(|b, a| a.collider == b.collider);
                Ok(out)
            })
        },
    )
}

/// Whether a collider takes part in solver contacts (and so in report-only contacts).
fn solid(co: &Collider) -> bool {
    co.is_enabled() && !co.is_sensor()
}

/// The report-only contacts for the current poses (ADR-16082): every listed pair, and every
/// pair of a report-only-group collider with a collider it would collide with, side A the lower
/// handle, sorted by pair then part, manifold and point.
pub(crate) fn report_only_contacts(physics: &PhysicsWorld, margin: f32) -> Vec<ReportedContact> {
    let rules = &physics.report_only;
    with_query_index_mut(physics, |index, colliders| {
        let mut pairs: BTreeSet<((u32, u32), (u32, u32))> = BTreeSet::new();
        for (a, b) in rules.pairs() {
            let (ha, hb) = (a.to_handle(), b.to_handle());
            if colliders.get(ha).is_some_and(solid) && colliders.get(hb).is_some_and(solid) && ha != hb {
                pairs.insert(super::phys_v2::pair(ha, hb));
            }
        }
        if rules.groups != 0 {
            let mut handles = Vec::new();
            for (handle, co) in colliders.iter() {
                if !solid(co) || co.collision_groups().memberships.bits() & rules.groups == 0 {
                    continue;
                }
                let Some(aabb) = index.aabb_of(handle) else {
                    continue;
                };
                handles.clear();
                index
                    .tree
                    .query(inflate(aabb, margin), u64::MAX, false, |_, packed| {
                        handles.push(unpack_collider(packed));
                        true
                    });
                for &other in &handles {
                    let Some(oc) = colliders.get(other) else {
                        continue;
                    };
                    let same_body = co.parent().is_some() && co.parent() == oc.parent();
                    if other == handle || same_body || !solid(oc) {
                        continue;
                    }
                    if !co.collision_groups().test(oc.collision_groups()) {
                        continue;
                    }
                    pairs.insert(super::phys_v2::pair(handle, other));
                }
            }
        }
        let mut out = Vec::new();
        let mut manifolds = Vec::new();
        for (ka, kb) in pairs {
            let (ha, hb) = (
                ColliderHandle::from_raw_parts(ka.0, ka.1),
                ColliderHandle::from_raw_parts(kb.0, kb.1),
            );
            let (Some(ca), Some(cb)) = (colliders.get(ha), colliders.get(hb)) else {
                continue;
            };
            let (Some(ea), Some(eb)) = (physics.entity_of_collider(ha), physics.entity_of_collider(hb))
            else {
                continue;
            };
            let (Some(pa), Some(pb)) = (index.pose_of(ha), index.pose_of(hb)) else {
                continue;
            };
            index.geometry.ensure(ha, ca);
            index.geometry.ensure(hb, cb);
            manifolds.clear();
            collide_parts(
                index.geometry.parts(ha),
                ct(&pa),
                index.geometry.parts(hb),
                ct(&pb),
                margin,
                Cid::from_rapier(hb),
                eb,
                &mut manifolds,
            );
            crate::contact_manifold::sort_manifolds(&mut manifolds);
            out.extend(manifolds.iter().map(|&manifold| ReportedContact {
                collider_a: Cid::from_rapier(ha),
                entity_a: ea,
                manifold,
            }));
        }
        out
    })
}
