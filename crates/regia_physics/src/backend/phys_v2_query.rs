// SPDX-License-Identifier: MPL-2.0
//! Core-backed spatial queries for `phys_v2` (ADR-15468).
//!
//! Ordinary `phys_v2` steps never maintain rapier's `BroadPhaseBvh` or refresh rapier collider
//! world poses. Instead, [`CoreQueryIndex`] owns a lazy [`regia_phys_core::aabb_tree::AabbTree`]
//! over live facade colliders whose world poses are derived directly from the authoritative core
//! body transforms (plus any pending facade/raw edits). It is synchronized only on demand when a
//! query or sensor overlap check actually runs after a step or topology/pose edit.

use std::collections::{BTreeSet, HashMap};

use rapier3d::geometry::{Collider, ColliderHandle, ColliderSet, InteractionGroups, Ray};
use rapier3d::math::{Pose, Vector};
use rapier3d::parry::query::ShapeCastOptions;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_phys_core::aabb_tree::{AabbTree, BoxCastInput, RayCastInput};
use regia_phys_core::linalg::{Aabb as CoreAabb, Vec3 as CoreVec3};

use super::phys_v2::{PairKey, V2State, ckey, pair};
use super::rapier::{
    INSIDE_START, exit_normal, heightfield_vertical_hit, starts_inside_at, surface_normal_and_distance_at,
};
use super::{ColliderId, PointHitRecord, QueryScope, RayHitRecord, ShapeHitRecord, ShapeQuery};
use crate::components::ColliderShape;
use crate::convert::{from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::step::{shape_axis_rotation, shape_to_shared_shape};
use crate::world::PhysicsWorld;

/// One collider entry in [`CoreQueryIndex`].
#[derive(Clone, Copy)]
struct IndexedCollider {
    proxy_id: i32,
    pose: Pose,
    aabb: CoreAabb,
    /// Local shape AABB used to detect in-place `Collider::set_shape` edits without rescanning
    /// unchanged geometry.
    local_aabb: CoreAabb,
}

/// Lazy core `AabbTree` spatial index over live facade colliders.
#[derive(Default)]
pub(crate) struct CoreQueryIndex {
    tree: AabbTree,
    entries: HashMap<ColliderHandle, IndexedCollider>,
    /// Reusable handle table mapping proxy `user_data` (packed `(index, generation)`) back to the
    /// collider handle without allocations.
    stale_scratch: Vec<ColliderHandle>,
}

impl CoreQueryIndex {
    /// Clears all cached proxies (e.g. after a rollback restore).
    pub(crate) fn clear(&mut self) {
        self.tree = AabbTree::new();
        self.entries.clear();
        self.stale_scratch.clear();
    }

    /// Synchronizes the tree with every enabled collider's authoritative pose and AABB.
    fn sync(&mut self, physics: &PhysicsWorld, state: &V2State, colliders: &ColliderSet) {
        let _span = tracing::trace_span!("phys_v2.query_index").entered();
        self.stale_scratch.clear();
        for &handle in self.entries.keys() {
            if !colliders.get(handle).is_some_and(Collider::is_enabled) {
                self.stale_scratch.push(handle);
            }
        }
        for handle in self.stale_scratch.drain(..) {
            if let Some(entry) = self.entries.remove(&handle) {
                self.tree.destroy_proxy(entry.proxy_id);
            }
        }
        for (handle, co) in colliders.iter() {
            if !co.is_enabled() {
                continue;
            }
            let world_pose = collider_world_pose(physics, state, co);
            let local_pose = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
            let local_aabb = rapier_aabb_to_core(co.shape().compute_aabb(&local_pose));
            if let Some(entry) = self.entries.get_mut(&handle) {
                if entry.pose == world_pose && entry.local_aabb == local_aabb {
                    continue;
                }
                let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                entry.pose = world_pose;
                entry.aabb = aabb;
                entry.local_aabb = local_aabb;
                self.tree.move_proxy(entry.proxy_id, aabb, false);
            } else {
                let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                let proxy_id = self.tree.create_proxy(aabb, 1, pack_collider(handle), false);
                self.entries.insert(
                    handle,
                    IndexedCollider {
                        proxy_id,
                        pose: world_pose,
                        aabb,
                        local_aabb,
                    },
                );
            }
        }
    }

    /// Cached authoritative pose of an indexed collider.
    #[inline]
    fn pose_of(&self, handle: ColliderHandle) -> Option<Pose> {
        self.entries.get(&handle).map(|e| e.pose)
    }

    /// Cached world AABB of an indexed collider.
    #[inline]
    fn aabb_of(&self, handle: ColliderHandle) -> Option<CoreAabb> {
        self.entries.get(&handle).map(|e| e.aabb)
    }
}

#[inline]
fn pack_collider(handle: ColliderHandle) -> u64 {
    let (index, generation) = ckey(handle);
    (u64::from(index) << 32) | u64::from(generation)
}

#[inline]
fn unpack_collider(packed: u64) -> ColliderHandle {
    ColliderHandle::from_raw_parts((packed >> 32) as u32, packed as u32)
}

#[inline]
fn core_vec(v: Vec3) -> CoreVec3 {
    CoreVec3::new(v.x, v.y, v.z)
}

#[inline]
fn rapier_aabb_to_core(aabb: rapier3d::parry::bounding_volume::Aabb) -> CoreAabb {
    CoreAabb {
        lower: CoreVec3::new(aabb.mins.x, aabb.mins.y, aabb.mins.z),
        upper: CoreVec3::new(aabb.maxs.x, aabb.maxs.y, aabb.maxs.z),
    }
}

/// Authoritative world pose of `co` from the core state (plus any pending facade/raw edit),
/// never materializing `PhysicsWorld::bodies` or `PhysicsWorld::colliders`.
pub(crate) fn collider_world_pose(physics: &PhysicsWorld, state: &V2State, co: &Collider) -> Pose {
    let Some(parent) = co.parent() else {
        return *co.position();
    };
    let local = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
    if let Some(body_pose) = body_pose_for_query(physics, state, parent) {
        body_pose * local
    } else {
        *co.position()
    }
}

/// Authoritative world pose of `handle` for queries and contact views.
pub(crate) fn body_pose_for_query(
    physics: &PhysicsWorld,
    state: &V2State,
    handle: rapier3d::dynamics::RigidBodyHandle,
) -> Option<Pose> {
    if physics.bodies.has_pending_change_for(handle)
        && let Some(pose) = physics.bodies.with_untracked(|store| {
            let rb = store.set.get(handle)?;
            let changed = store.written_of(handle).is_none_or(|w| {
                let now = super::phys_v2::Written::of(rb);
                now.pose != w.pose
            });
            changed.then_some(*rb.position())
        })
    {
        return Some(pose);
    }
    if let Some(pose) = state.authoritative_body_pose(handle) {
        return Some(pose);
    }
    physics
        .bodies
        .with_untracked(|store| store.set.get(handle).map(|rb| *rb.position()))
}

/// Runs `f` with the synchronized [`CoreQueryIndex`] and untracked [`ColliderSet`].
fn with_query_index<R>(physics: &PhysicsWorld, f: impl FnOnce(&CoreQueryIndex, &ColliderSet) -> R) -> R {
    let state = physics.backend.v2.read();
    physics.colliders.with_untracked(|colliders| {
        let mut index = state.lock_query_index();
        if state.query_index_is_dirty() {
            index.sync(physics, &state, colliders);
            state.clear_query_index_dirty();
        }
        f(&index, colliders)
    })
}

/// Finite traversal distance for `AabbTree::ray_cast` / `box_cast`: avoids `0.0 * inf = NaN` when
/// the caller passes `max_distance = f32::INFINITY` while still passing exact `max_distance` to
/// per-shape tests.
fn finite_tree_distance(tree: &AabbTree, origin: CoreVec3, max_distance: f32) -> f32 {
    if max_distance.is_finite() {
        return max_distance;
    }
    let root = tree.root_aabb();
    let diag = (root.upper - root.lower).length();
    let to_lo = (root.lower - origin).length();
    let to_hi = (root.upper - origin).length();
    let reach = diag + to_lo.max(to_hi) + 1.0;
    if reach.is_finite() && reach > 0.0 {
        reach
    } else {
        1.0e18
    }
}

/// Tests whether `handle` passes `scope` (layer mask, sensor exclusion, query-only/complex twin
/// rules, entity predicate) and returns its reported owner `(owner_handle, entity)`.
fn filter_candidate(
    physics: &PhysicsWorld,
    colliders: &ColliderSet,
    scope: &QueryScope<'_>,
    handle: ColliderHandle,
    co: &Collider,
    groups: InteractionGroups,
    roles: bool,
) -> Option<(ColliderHandle, Entity)> {
    let owner = if roles {
        physics.query_role_test_in(
            colliders,
            handle,
            co,
            groups,
            scope.complex,
            scope.exclude_sensors,
        )?
    } else {
        if scope.exclude_sensors && co.is_sensor() {
            return None;
        }
        if !co.collision_groups().test(groups) {
            return None;
        }
        handle
    };
    let entity = physics.entity_of_collider(owner)?;
    (scope.allow)(entity).then_some((owner, entity))
}

fn scope_groups(scope: &QueryScope<'_>) -> InteractionGroups {
    match scope.layers {
        Some(layers) => layers.query_groups(scope.from_layer, scope.layer_mask),
        None => InteractionGroups::all(),
    }
}

/// Core-backed `QueryOps::ray_closest`.
pub(crate) fn ray_closest(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    origin: Vec3,
    dir: Vec3,
    max_distance: f32,
) -> Option<RayHitRecord> {
    let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let core_origin = core_vec(origin);
    let core_dir = core_vec(dir);

    with_query_index(physics, |index, colliders| {
        let tree_dist = finite_tree_distance(&index.tree, core_origin, max_distance);
        let cast_pass = |solid: bool| -> Option<(ColliderHandle, ColliderHandle, Entity, f32, Vec3)> {
            let mut best: Option<(ColliderHandle, ColliderHandle, Entity, f32, Vec3)> = None;
            let input = RayCastInput {
                origin: core_origin,
                translation: core_dir,
                max_fraction: tree_dist,
            };
            index.tree.ray_cast(&input, u64::MAX, false, |_, _, packed| {
                let handle = unpack_collider(packed);
                let Some(co) = colliders.get(handle) else {
                    return -1.0;
                };
                let Some((owner, entity)) =
                    filter_candidate(physics, colliders, scope, handle, co, groups, roles)
                else {
                    return -1.0;
                };
                let Some(pose) = index.pose_of(handle) else {
                    return -1.0;
                };
                let current_max = best.map_or(max_distance, |b| b.3);
                let Some(hit) = co
                    .shape()
                    .cast_ray_and_get_normal(&pose, &ray, current_max, solid)
                else {
                    return -1.0;
                };
                if !hit.time_of_impact.is_finite() {
                    return -1.0;
                }
                let better = best.is_none_or(|b| {
                    hit.time_of_impact
                        .total_cmp(&b.3)
                        .then_with(|| ckey(handle).cmp(&ckey(b.0)))
                        .is_lt()
                });
                if better {
                    best = Some((
                        handle,
                        owner,
                        entity,
                        hit.time_of_impact,
                        from_rapier_vec3(hit.normal),
                    ));
                    if hit.time_of_impact > 0.0 && hit.time_of_impact.is_finite() {
                        hit.time_of_impact.next_up()
                    } else {
                        -1.0
                    }
                } else {
                    -1.0
                }
            });
            best
        };

        let mut best = cast_pass(true);
        let mut exit = false;
        if let Some((handle, _, _, toi, _)) = best
            && toi <= INSIDE_START
            && let (Some(co), Some(pose)) = (colliders.get(handle), index.pose_of(handle))
            && starts_inside_at(co.shape(), &pose, origin)
        {
            best = cast_pass(false);
            if let Some((h2, _, _, _, _)) = best
                && let (Some(co2), Some(pose2)) = (colliders.get(h2), index.pose_of(h2))
            {
                exit = starts_inside_at(co2.shape(), &pose2, origin);
            }
        }

        // ADR-8715: vertical ray exactly on a heightfield cell line.
        for (handle, owner, entity, toi, normal) in heightfield_line_hits_core(
            physics,
            index,
            colliders,
            scope,
            groups,
            roles,
            &ray,
            max_distance,
        ) {
            let better = best.is_none_or(|b| toi < b.3);
            if better {
                best = Some((handle, owner, entity, toi, from_rapier_vec3(normal)));
                exit = false;
            }
        }

        let (_, owner, entity, toi, mut normal) = best?;
        if exit {
            normal = exit_normal(normal, dir);
        }
        Some(RayHitRecord {
            collider: ColliderId::from_rapier(owner),
            entity,
            toi,
            normal,
        })
    })
}

/// Core-backed `QueryOps::ray_all`.
pub(crate) fn ray_all(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    origin: Vec3,
    dir: Vec3,
    max_distance: f32,
) -> Vec<RayHitRecord> {
    let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let core_origin = core_vec(origin);
    let core_dir = core_vec(dir);

    with_query_index(physics, |index, colliders| {
        let tree_dist = finite_tree_distance(&index.tree, core_origin, max_distance);
        let input = RayCastInput {
            origin: core_origin,
            translation: core_dir,
            max_fraction: tree_dist,
        };
        let mut out = Vec::new();
        index.tree.ray_cast(&input, u64::MAX, false, |_, _, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = colliders.get(handle) else {
                return -1.0;
            };
            let Some((owner, entity)) =
                filter_candidate(physics, colliders, scope, handle, co, groups, roles)
            else {
                return -1.0;
            };
            let Some(pose) = index.pose_of(handle) else {
                return -1.0;
            };
            let Some(hit) = co
                .shape()
                .cast_ray_and_get_normal(&pose, &ray, max_distance, true)
            else {
                return -1.0;
            };
            let (toi, normal) =
                if hit.time_of_impact <= INSIDE_START && starts_inside_at(co.shape(), &pose, origin) {
                    let Some(exit) = co
                        .shape()
                        .cast_ray_and_get_normal(&pose, &ray, max_distance, false)
                    else {
                        return -1.0;
                    };
                    (
                        exit.time_of_impact,
                        exit_normal(from_rapier_vec3(exit.normal), dir),
                    )
                } else {
                    (hit.time_of_impact, from_rapier_vec3(hit.normal))
                };
            let point = origin + dir * toi;
            if toi.is_finite() && normal.is_finite() && point.is_finite() {
                out.push(RayHitRecord {
                    collider: ColliderId::from_rapier(owner),
                    entity,
                    toi,
                    normal,
                });
            }
            -1.0
        });
        for (_, owner, entity, toi, normal) in heightfield_line_hits_core(
            physics,
            index,
            colliders,
            scope,
            groups,
            roles,
            &ray,
            max_distance,
        ) {
            let normal = from_rapier_vec3(normal);
            let point = origin + dir * toi;
            if toi.is_finite() && normal.is_finite() && point.is_finite() {
                out.push(RayHitRecord {
                    collider: ColliderId::from_rapier(owner),
                    entity,
                    toi,
                    normal,
                });
            }
        }
        out
    })
}

/// Vertical heightfield cell-line hits missed by parry's ray cast (ADR-8715), on [`CoreQueryIndex`].
#[allow(clippy::too_many_arguments)]
fn heightfield_line_hits_core(
    physics: &PhysicsWorld,
    index: &CoreQueryIndex,
    colliders: &ColliderSet,
    scope: &QueryScope<'_>,
    groups: InteractionGroups,
    roles: bool,
    ray: &Ray,
    max_toi: f32,
) -> Vec<(ColliderHandle, ColliderHandle, Entity, f32, Vector)> {
    let (o, d) = (ray.origin, ray.dir);
    if d.x != 0.0 || d.z != 0.0 || d.y == 0.0 {
        return Vec::new();
    }
    let (lo, hi) = if d.y < 0.0 {
        (o.y - max_toi, o.y)
    } else {
        (o.y, o.y + max_toi)
    };
    let aabb = CoreAabb {
        lower: CoreVec3::new(o.x, lo, o.z),
        upper: CoreVec3::new(o.x, hi, o.z),
    };
    let mut out = Vec::new();
    index.tree.query(aabb, u64::MAX, false, |_, packed| {
        let handle = unpack_collider(packed);
        let Some(co) = colliders.get(handle) else {
            return true;
        };
        let Some(field) = co.shape().as_heightfield() else {
            return true;
        };
        let Some((owner, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
        else {
            return true;
        };
        let Some(pose) = index.pose_of(handle) else {
            return true;
        };
        if co.shape().cast_ray(&pose, ray, max_toi, true).is_some() {
            return true;
        }
        if let Some((toi, normal)) = heightfield_vertical_hit(field, &pose, ray, max_toi) {
            out.push((handle, owner, entity, toi, normal));
        }
        true
    });
    out
}

/// Core-backed `QueryOps::shape_cast`.
pub(crate) fn shape_cast(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    shape: &ColliderShape,
    pose: (Vec3, Quat),
    dir: Vec3,
    max_distance: f32,
) -> ShapeQuery<Option<ShapeHitRecord>> {
    let Some(shared) = shape_to_shared_shape(shape) else {
        return ShapeQuery::InvalidShape;
    };
    let axis_rot = shape_axis_rotation(shape);
    let rapier_pose = to_rapier_pose(pose.0, pose.1 * axis_rot);
    let velocity = to_rapier_vec3(dir);
    let options = ShapeCastOptions {
        max_time_of_impact: max_distance,
        target_distance: 0.0,
        stop_at_penetration: true,
        compute_impact_geometry_on_penetration: true,
    };
    let start_aabb = rapier_aabb_to_core(shared.compute_aabb(&rapier_pose));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let core_dir = core_vec(dir);

    ShapeQuery::Done(with_query_index(physics, |index, colliders| {
        let tree_dist = finite_tree_distance(&index.tree, core_vec(pose.0), max_distance);
        let input = BoxCastInput {
            aabb: start_aabb,
            translation: core_dir,
            max_fraction: tree_dist,
        };
        let mut best: Option<(ColliderHandle, ShapeHitRecord)> = None;
        index.tree.box_cast(&input, u64::MAX, false, |_, _, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = colliders.get(handle) else {
                return -1.0;
            };
            let Some((_, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
            else {
                return -1.0;
            };
            let Some(world_pose) = index.pose_of(handle) else {
                return -1.0;
            };
            let mut local_opts = options;
            if let Some((_, b)) = best {
                local_opts.max_time_of_impact = b.toi;
            }
            let Ok(Some(hit)) = rapier3d::parry::query::cast_shapes(
                &world_pose,
                Vector::ZERO,
                co.shape(),
                &rapier_pose,
                velocity,
                &*shared,
                local_opts,
            ) else {
                return -1.0;
            };
            if !hit.time_of_impact.is_finite() {
                return -1.0;
            }
            let better = best.is_none_or(|(bh, b)| {
                hit.time_of_impact
                    .total_cmp(&b.toi)
                    .then_with(|| ckey(handle).cmp(&ckey(bh)))
                    .is_lt()
            });
            if better {
                let point = from_rapier_vec3(world_pose.transform_point(hit.witness1));
                let normal = from_rapier_vec3(world_pose.rotation * hit.normal1);
                best = Some((
                    handle,
                    ShapeHitRecord {
                        entity,
                        point,
                        normal,
                        toi: hit.time_of_impact,
                    },
                ));
                if hit.time_of_impact > 0.0 && hit.time_of_impact.is_finite() {
                    hit.time_of_impact.next_up()
                } else {
                    -1.0
                }
            } else {
                -1.0
            }
        });
        best.map(|(_, record)| record)
    }))
}

/// Core-backed `QueryOps::overlap_shape`.
pub(crate) fn overlap_shape(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    shape: &ColliderShape,
    pose: (Vec3, Quat),
) -> ShapeQuery<Vec<(ColliderId, Entity)>> {
    let Some(shared) = shape_to_shared_shape(shape) else {
        return ShapeQuery::InvalidShape;
    };
    let axis_rot = shape_axis_rotation(shape);
    let rapier_pose = to_rapier_pose(pose.0, pose.1 * axis_rot);
    let query_aabb = rapier_aabb_to_core(shared.compute_aabb(&rapier_pose));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();

    ShapeQuery::Done(with_query_index(physics, |index, colliders| {
        let mut out = Vec::new();
        index.tree.query(query_aabb, u64::MAX, false, |_, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = colliders.get(handle) else {
                return true;
            };
            let Some((owner, entity)) =
                filter_candidate(physics, colliders, scope, handle, co, groups, roles)
            else {
                return true;
            };
            let Some(world_pose) = index.pose_of(handle) else {
                return true;
            };
            if rapier3d::parry::query::intersection_test(&world_pose, co.shape(), &rapier_pose, &*shared)
                .is_ok_and(|i| i.intersecting)
            {
                out.push((ColliderId::from_rapier(owner), entity));
            }
            true
        });
        out
    }))
}

/// Core-backed `QueryOps::overlap_box`.
pub(crate) fn overlap_box(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    min: Vec3,
    max: Vec3,
) -> Vec<(ColliderId, Entity)> {
    let query_aabb = CoreAabb {
        lower: core_vec(min),
        upper: core_vec(max),
    };
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();

    with_query_index(physics, |index, colliders| {
        let mut out = Vec::new();
        index.tree.query(query_aabb, u64::MAX, false, |_, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = colliders.get(handle) else {
                return true;
            };
            let Some((owner, entity)) =
                filter_candidate(physics, colliders, scope, handle, co, groups, roles)
            else {
                return true;
            };
            if index.aabb_of(handle).is_some_and(|a| a.overlaps(query_aabb)) {
                out.push((ColliderId::from_rapier(owner), entity));
            }
            true
        });
        out
    })
}

/// Core-backed `QueryOps::closest_point`.
pub(crate) fn closest_point(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    point: Vec3,
    max_distance: f32,
) -> Option<PointHitRecord> {
    let q = to_rapier_vec3(point);
    let core_point = core_vec(point);
    let max_sq = if max_distance.is_finite() {
        let sq = max_distance * max_distance;
        if sq.is_finite() {
            sq.next_up()
        } else {
            f32::INFINITY
        }
    } else {
        f32::INFINITY
    };
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();

    with_query_index(physics, |index, colliders| {
        let mut best: Option<(ColliderHandle, f32, PointHitRecord)> = None;
        index
            .tree
            .query_closest(core_point, max_sq, u64::MAX, false, |min_sq, _, packed| {
                let handle = unpack_collider(packed);
                let Some(co) = colliders.get(handle) else {
                    return min_sq;
                };
                let Some((_, entity)) =
                    filter_candidate(physics, colliders, scope, handle, co, groups, roles)
                else {
                    return min_sq;
                };
                let Some(world_pose) = index.pose_of(handle) else {
                    return min_sq;
                };
                let projection = co.shape().project_point(&world_pose, q, true);
                let proj_pt = from_rapier_vec3(projection.point);
                let dist_sq = (point - proj_pt).length_squared();
                if !dist_sq.is_finite() || (max_distance.is_finite() && dist_sq > max_distance * max_distance)
                {
                    return min_sq;
                }
                let better = best.is_none_or(|(bh, b_sq, _)| {
                    dist_sq
                        .total_cmp(&b_sq)
                        .then_with(|| ckey(handle).cmp(&ckey(bh)))
                        .is_lt()
                });
                if better {
                    let (normal, distance) = surface_normal_and_distance_at(co.shape(), &world_pose, point);
                    if !distance.is_finite() {
                        return min_sq;
                    }
                    best = Some((
                        handle,
                        dist_sq,
                        PointHitRecord {
                            entity,
                            point: proj_pt,
                            is_inside: projection.is_inside,
                            normal,
                            distance,
                        },
                    ));
                    if dist_sq > 0.0 { dist_sq.next_up() } else { min_sq }
                } else {
                    min_sq
                }
            });
        best.map(|(_, _, record)| record)
    })
}

/// Computes active sensor overlaps for `emit_events` directly on [`CoreQueryIndex`] without
/// touching rapier's `broad_phase` or materializing `bodies`/`colliders`.
pub(crate) fn sensor_overlaps(
    physics: &PhysicsWorld,
    state: &V2State,
    colliders: &ColliderSet,
    sensors: &[ColliderHandle],
    prev_sensing: &BTreeSet<PairKey>,
) -> BTreeSet<PairKey> {
    let mut sensing = BTreeSet::new();
    if sensors.is_empty() {
        return sensing;
    }
    let mut index = state.lock_query_index();
    if state.query_index_is_dirty() {
        index.sync(physics, state, colliders);
        state.clear_query_index_dirty();
    }
    for &sensor in sensors {
        let Some(co) = colliders.get(sensor) else {
            continue;
        };
        if !co.is_sensor() || !co.is_enabled() {
            continue;
        }
        let Some(sensor_pose) = index.pose_of(sensor) else {
            continue;
        };
        let Some(sensor_aabb) = index.aabb_of(sensor) else {
            continue;
        };
        let sensor_groups = co.collision_groups();
        let sensor_parent = co.parent();
        let sensor_moves = sensor_parent.is_some_and(|p| !state.is_body_static_or_untracked(physics, p));
        index.tree.query(sensor_aabb, u64::MAX, false, |_, packed| {
            let other = unpack_collider(packed);
            if other == sensor {
                return true;
            }
            let Some(other_co) = colliders.get(other) else {
                return true;
            };
            if other_co.is_sensor() || !other_co.is_enabled() {
                return true;
            }
            if !other_co.collision_groups().test(sensor_groups) {
                return true;
            }
            if sensor_parent.is_some() && other_co.parent() == sensor_parent {
                return true;
            }
            let other_moves = other_co
                .parent()
                .is_some_and(|p| state.is_body_dynamic_or_untracked(physics, p));
            if !(sensor_moves || other_moves) {
                return true;
            }
            let Some(other_pose) = index.pose_of(other) else {
                return true;
            };
            if !rapier3d::parry::query::intersection_test(
                &sensor_pose,
                co.shape(),
                &other_pose,
                other_co.shape(),
            )
            .is_ok_and(|i| i.intersecting)
            {
                return true;
            }
            let key = pair(sensor, other);
            if !prev_sensing.contains(&key)
                && rapier3d::parry::query::contact(
                    &sensor_pose,
                    co.shape(),
                    &other_pose,
                    other_co.shape(),
                    0.0,
                )
                .is_ok_and(|hit| hit.is_none_or(|contact| contact.dist > 0.0))
            {
                return true;
            }
            sensing.insert(key);
            true
        });
    }
    sensing
}
