// SPDX-License-Identifier: MPL-2.0
//! The rapier store and query seam: the traits of [`crate::backend`] over [`PhysicsWorld`]'s
//! rapier sets. Stepping is [`super::phys_v2::step_world`].
//!
//! Provenance: rapier3d public API (Apache-2.0), rapier.rs/docs — rigid-body and collider
//! builders, `QueryPipeline`; this module maps Regia plain types onto the store.

use rapier3d::dynamics::RigidBodyHandle;
#[cfg(test)]
use rapier3d::dynamics::{MassProperties, RigidBodyBuilder, RigidBodyType};
use rapier3d::geometry::{ColliderHandle, Ray};
use rapier3d::pipeline::{ActiveEvents, ActiveHooks};
use regia_core::math::det::{quat_mul, quat_rotate};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;

use super::phys_v2_store::{OwnBodyRecord, OwnColliderRecord, OwnStore};
use super::{
    BodyDesc, BodyId, BodyOps, BodyState, ColliderId, EventSource, ImpulseOutcome, PointHitRecord, QueryOps,
    QueryScope, RayHitRecord, ShapeHitRecord, ShapeOps, ShapeQuery, StepOutcome, StepParams, WorldBackend,
};
#[cfg(test)]
use crate::components::{BodyKind, Mass, RigidBody as BodyComp};
use crate::components::{Collider as ColliderComp, ColliderRole, ColliderShape};
use crate::convert::{from_rapier_pose, from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::events::RawEvent;
use crate::layers::PhysicsLayers;
use crate::step::{shape_axis_rotation, shape_to_shared_shape};
use crate::world::PhysicsWorld;

// ---------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------
/// Builds a rapier rigid body from the ECS `RigidBody` (+ optional `Mass`) at `pose`.
///
/// Non-finite `damping` or `gravity_scale`, and an explicit `Mass` that is not finite and
/// strictly positive in its mass and principal moments, are substituted with the builder
/// defaults (0, 1, no extra mass) rather than handed to rapier; the returned count is the
/// number of substituted fields (counted once per field in
/// [`PhysicsWorld::non_finite_inputs`] by the caller, ADR-1507).
#[cfg(test)]
pub(crate) fn build_rapier_body(
    body: &BodyComp,
    mass: Option<&Mass>,
    pose: (Vec3, Quat),
) -> (rapier3d::dynamics::RigidBody, u32) {
    let mut non_finite = 0u32;
    let linear_damping = if body.linear_damping.is_finite() {
        body.linear_damping
    } else {
        non_finite += 1;
        0.0
    };
    let angular_damping = if body.angular_damping.is_finite() {
        body.angular_damping
    } else {
        non_finite += 1;
        0.0
    };
    let gravity_scale = if body.gravity_scale.is_finite() {
        body.gravity_scale
    } else {
        non_finite += 1;
        1.0
    };
    let body_type = rapier_body_type(body.kind);
    // `pose`, not `translation` + `rotation(axis-angle)`: the axis-angle vector goes through
    // `atan2` and rapier's `sin`/`cos`, whose last digit differs per platform libm, while the
    // pose copies the quaternion bits (spec 15 § 5, cross-platform lockstep).
    let mut builder = RigidBodyBuilder::new(body_type)
        .pose(to_rapier_pose(pose.0, pose.1))
        .linear_damping(linear_damping)
        .angular_damping(angular_damping)
        .gravity_scale(gravity_scale)
        .locked_axes(body.locked_axes.to_rapier())
        .dominance_group(body.dominance_group)
        .can_sleep(body.can_sleep)
        .sleeping(body.start_asleep && body.can_sleep && body.kind == BodyKind::Dynamic);
    if body.ccd {
        builder = builder.ccd_enabled(true);
    }
    if let Some(Mass::Explicit {
        mass,
        center_of_mass,
        principal_inertia,
    }) = mass
    {
        if crate::step::explicit_mass_usable(*mass, *center_of_mass, *principal_inertia) {
            // Rapier adds these on top of the collider-derived mass (see `Mass` docs).
            builder = builder.additional_mass_properties(MassProperties::new(
                to_rapier_vec3(*center_of_mass),
                *mass,
                to_rapier_vec3(*principal_inertia),
            ));
        } else {
            non_finite += 1;
        }
    }
    (builder.build(), non_finite)
}
/// The rapier body type of a body kind.
#[cfg(test)]
fn rapier_body_type(kind: BodyKind) -> RigidBodyType {
    match kind {
        BodyKind::Dynamic => RigidBodyType::Dynamic,
        BodyKind::Kinematic => RigidBodyType::KinematicPositionBased,
        BodyKind::Static => RigidBodyType::Fixed,
    }
}
/// A collider's material numbers as rapier may take them, and how many were substituted.
///
/// Density, friction and restitution must be finite and not negative (a NaN or infinite
/// density gives the body NaN mass properties, a negative one a negative mass); the contact
/// force threshold must not be NaN (infinity means "never"). An out-of-domain value becomes the
/// `Collider` default (ADR-1507, audit-v035-numerics H2). Valid values pass unchanged.
fn collider_material(collider: &ColliderComp) -> ([f32; 4], u32) {
    let defaults = ColliderComp::default();
    let mut substituted = 0u32;
    let mut pick = |value: f32, default: f32, ok: bool| {
        if ok {
            value
        } else {
            substituted += 1;
            default
        }
    };
    let in_domain = |v: f32| v.is_finite() && v >= 0.0;
    let material = [
        pick(collider.friction, defaults.friction, in_domain(collider.friction)),
        pick(
            collider.restitution,
            defaults.restitution,
            in_domain(collider.restitution),
        ),
        pick(collider.density, defaults.density, in_domain(collider.density)),
        pick(
            collider.contact_force_threshold,
            defaults.contact_force_threshold,
            !collider.contact_force_threshold.is_nan(),
        ),
    ];
    (material, substituted)
}
/// Builds a rapier collider builder from the ECS `Collider` component (spec 15 § 2).
///
/// `None` for an invalid shape, or for `sensor = true` with [`ColliderRole::QueryOnly`]. The
/// second value counts the material numbers substituted with defaults (see
/// `collider_material`), for [`PhysicsWorld::non_finite_inputs`].
///
/// A query-only collider gets empty collision and solver groups (rapier pairs two colliders
/// only when each one's membership meets the other's filter, so it never enters a contact or
/// intersection pair and raises no event), no active events and zero density (no mass). It is
/// also flagged as a rapier sensor, so the engine's own sweeps that skip sensors (character
/// moves, hover and vehicle rays, CCD) skip it too; the facade's query predicate finds it
/// through [`PhysicsWorld`]'s query-only record and applies the sensor test itself.
pub(crate) fn build_rapier_collider(
    collider: &ColliderComp,
    layers: &PhysicsLayers,
) -> Option<(rapier3d::geometry::ColliderBuilder, u32)> {
    let role = collider.effective_role()?;
    let shared = shape_to_shared_shape(&collider.shape)?;
    let ([friction, restitution, density, contact_force_threshold], substituted) =
        collider_material(collider);
    let offset = to_rapier_pose(
        collider.offset.translation,
        quat_mul(collider.offset.rotation, shape_axis_rotation(&collider.shape)),
    );
    let mut events = ActiveEvents::empty();
    if collider.active_events.collision {
        events |= ActiveEvents::COLLISION_EVENTS;
    }
    if collider.active_events.contact_force {
        events |= ActiveEvents::CONTACT_FORCE_EVENTS;
    }
    let mut groups = layers.rapier_interaction_groups(&collider.layer);
    let mut density = density;
    if role == ColliderRole::QueryOnly {
        groups = rapier3d::geometry::InteractionGroups::none();
        density = 0.0;
        events = ActiveEvents::empty();
    }
    Some((
        rapier3d::geometry::ColliderBuilder::new(shared)
            .position(offset)
            .sensor(role != ColliderRole::Solid)
            .friction(friction)
            .restitution(restitution)
            .density(density)
            .friction_combine_rule(collider.friction_combine.to_rapier())
            .restitution_combine_rule(collider.restitution_combine.to_rapier())
            .collision_groups(groups)
            .solver_groups(groups)
            .active_events(events)
            .contact_force_event_threshold(contact_force_threshold),
        substituted,
    ))
}
impl PhysicsWorld {
    /// Inserts an own-store collider record against `body` and records the entity maps without
    /// constructing a rapier `Collider` or parry `SharedShape`.
    fn insert_own_collider(
        &mut self,
        entity: Entity,
        body: RigidBodyHandle,
        rec: OwnColliderRecord,
    ) -> ColliderId {
        let handle = {
            let PhysicsWorld {
                bodies, colliders, ..
            } = self;
            colliders.insert_with_parent_for_facade(rec, body, bodies)
        };
        self.register_collider(handle, entity);
        super::phys_v2::enqueue_attach_collider(self, body, handle);
        ColliderId::from_rapier(handle)
    }
}

// ---------------------------------------------------------------------------
// World, bodies, shapes
// ---------------------------------------------------------------------------

impl WorldBackend for PhysicsWorld {
    #[cfg(feature = "capture")]
    fn set_step_observer(
        &mut self,
        observer: Option<Box<dyn crate::capture::StepObserver>>,
    ) -> Option<Box<dyn crate::capture::StepObserver>> {
        self.capture.set(observer)
    }
    #[cfg(feature = "capture")]
    fn capture_begin_frame(&mut self) {
        self.capture.begin_frame();
    }
    #[cfg(feature = "capture")]
    #[inline]
    fn capture_after_step(&mut self, step: u64, dt: f32) {
        crate::capture::after_step(self, step, dt);
    }

    fn wake_sleeping_dynamic_bodies(&mut self) {
        {
            super::phys_v2::enqueue_wake_sleeping_dynamic(self);
        }
    }

    fn step_world(&mut self, gravity: Vec3, params: StepParams) -> StepOutcome {
        super::phys_v2::step_world(self, gravity, params)
    }
}

impl PhysicsWorld {
    /// The rapier [`ActiveHooks`] flags the installed facade hooks need on every collider.
    fn collider_hook_flags(&self) -> ActiveHooks {
        let mut flags = ActiveHooks::empty();
        if self.contact_filter.is_some() {
            flags |= ActiveHooks::FILTER_CONTACT_PAIRS;
        }
        if self.contact_pre_solve.is_some() {
            flags |= ActiveHooks::MODIFY_SOLVER_CONTACTS;
        }
        flags
    }
    /// Puts the current [`ActiveHooks`] flags on every existing collider (a hook install or clear
    /// changes them; a collider built later gets the same flags in `insert_collider_for`).
    pub(crate) fn sync_collider_hooks(&mut self) {
        let flags = self.collider_hook_flags();

        {
            super::phys_v2::sync_collider_hooks_own(self, flags);
        }
    }
}

impl BodyOps for PhysicsWorld {
    fn insert_body(&mut self, entity: Entity, desc: BodyDesc<'_>, pose: (Vec3, Quat)) -> (BodyId, u32) {
        let (rec, substituted) = match desc {
            BodyDesc::Full { body, mass } => OwnBodyRecord::from_ecs(body, mass, pose),
            BodyDesc::Legacy(kind) => (OwnBodyRecord::from_legacy_kind(kind, pose), 0),
        };
        let handle = self.bodies.insert_for_facade(rec);
        self.register_body(handle, entity);
        super::phys_v2::enqueue_insert_body(self, handle);
        (BodyId::from_rapier(handle), substituted)
    }

    fn remove_body_id(&mut self, body: BodyId) {
        self.remove_body(body);
    }

    fn body_is_dynamic(&self, body: BodyId) -> bool {
        {
            let state = self.backend.v2.read();
            state.is_body_dynamic_or_untracked(self, body.to_handle())
        }
    }

    fn body_state(&self, body: BodyId) -> Option<BodyState> {
        {
            let handle = body.to_handle();
            let v2 = self.backend.v2.read();
            if !self.bodies.has_raw_deref_mut() && !v2.store.bodies.contains(handle.into_raw_parts()) {
                return None;
            }
            if self.bodies.has_pending_change_for(handle)
                && let Some(raw_state) = self.bodies.with_existing_compat(|store| {
                    let rb = store.set.get(handle)?;
                    if let Some(state) = v2.body_state_with_raw(body, Some((rb, store.get_written(handle)))) {
                        return Some(state);
                    }
                    let ov = v2.pending_overlay(handle);
                    let (translation, rotation) = ov
                        .and_then(|o| o.pose)
                        .unwrap_or_else(|| from_rapier_pose(rb.position()));
                    let linear = ov
                        .and_then(|o| o.linear)
                        .unwrap_or_else(|| from_rapier_vec3(rb.linvel()));
                    let angular = ov
                        .and_then(|o| o.angular)
                        .unwrap_or_else(|| from_rapier_vec3(rb.angvel()));
                    Some(BodyState {
                        is_dynamic: rb.is_dynamic(),
                        is_kinematic: rb.is_kinematic(),
                        translation,
                        rotation,
                        linear,
                        angular,
                    })
                })
            {
                return raw_state;
            }
            v2.body_state_own(body)
        }
    }

    fn set_next_kinematic_pose(&mut self, body: BodyId, translation: Vec3, rotation: Quat) {
        {
            super::phys_v2::enqueue_set_kinematic_target(self, body.to_handle(), translation, rotation);
        }
    }

    fn set_body_velocity(&mut self, body: BodyId, linear: Vec3, angular: Vec3) {
        if linear != Vec3::ZERO || angular != Vec3::ZERO {
            self.launch_start_asleep(body.to_handle());
        }

        {
            super::phys_v2::enqueue_set_velocity(self, body.to_handle(), linear, angular);
        }
    }

    fn set_body_force(&mut self, body: BodyId, force: Vec3, torque: Vec3) {
        if force != Vec3::ZERO || torque != Vec3::ZERO {
            self.launch_start_asleep(body.to_handle());
        }

        {
            super::phys_v2::enqueue_set_force(self, body.to_handle(), force, torque);
        }
    }

    fn apply_body_impulse(&mut self, body: BodyId, impulse: Vec3, torque_impulse: Vec3) -> ImpulseOutcome {
        {
            let outcome =
                super::phys_v2::enqueue_apply_impulse(self, body.to_handle(), impulse, torque_impulse);
            if outcome == ImpulseOutcome::Applied && (impulse != Vec3::ZERO || torque_impulse != Vec3::ZERO) {
                self.launch_start_asleep(body.to_handle());
            }
            outcome
        }
    }
}

impl ShapeOps for PhysicsWorld {
    fn insert_collider_for(
        &mut self,
        entity: Entity,
        body: BodyId,
        collider: &ColliderComp,
        layers: &PhysicsLayers,
    ) -> Option<(ColliderId, u32)> {
        let flags = self.collider_hook_flags();
        let (rec, substituted) = OwnColliderRecord::from_ecs(collider, layers, flags)?;
        let twin = if collider.query_shape.is_some() {
            let twin = OwnColliderRecord::query_twin_from_ecs(collider, &rec);
            if twin.is_none() {
                tracing::warn!(
                    target: "regia_physics",
                    "query_shape on {entity:?} is invalid or reaches more than {} m outside the collider's bounds; complex queries use the collider's shape",
                    regia_phys_core::body::MAX_QUERY_GEOMETRY_OVERHANG
                );
            }
            twin
        } else {
            None
        };
        let id = self.insert_own_collider(entity, body.to_handle(), rec);
        let handle = id.to_handle();
        if collider.effective_role() == Some(ColliderRole::QueryOnly) {
            let category = layers.interaction_groups(&collider.layer).memberships;
            self.query_only.insert(handle, category);
            self.backend.v2.write().mark_colliders_meta_dirty();
        }
        if let Some(twin) = twin {
            let twin_handle = {
                let PhysicsWorld {
                    bodies, colliders, ..
                } = self;
                colliders.insert_with_parent_for_facade(twin, body.to_handle(), bodies)
            };
            self.query_twins.insert(twin_handle, handle);
            self.twin_of.insert(handle, twin_handle);
            super::phys_v2::enqueue_attach_collider(self, body.to_handle(), twin_handle);
        }
        Some((id, substituted))
    }

    fn insert_shape_collider(
        &mut self,
        entity: Entity,
        body: BodyId,
        shape: &ColliderShape,
    ) -> Option<ColliderId> {
        let flags = self.collider_hook_flags();
        let rec = OwnColliderRecord::from_bare_shape(shape, flags)?;
        Some(self.insert_own_collider(entity, body.to_handle(), rec))
    }

    fn remove_collider_id(&mut self, collider: ColliderId) {
        self.remove_collider(collider);
    }

    fn collider_parent(&self, collider: ColliderId) -> Option<BodyId> {
        {
            self.backend
                .v2
                .read()
                .store
                .collider(collider.to_handle())
                .and_then(|c| c.parent)
                .map(BodyId::from_rapier)
        }
    }
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

impl EventSource for PhysicsWorld {
    fn drain_step_events(&self) -> Vec<RawEvent> {
        self.event_buffer.drain()
    }

    fn pair_participant(&self, collider: ColliderId) -> Option<(Entity, bool)> {
        self.event_participant(collider.to_handle())
    }

    fn collider_entity(&self, collider: ColliderId) -> Option<Entity> {
        self.entity_of_collider(collider)
    }
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------
/// Below this distance (meters) the query point counts as on the surface, and the normal comes
/// from the surface feature instead of the point-to-surface direction.
const ON_SURFACE: f32 = 1e-6;
/// The outward normal and signed distance from `point` to `collider`'s surface (ADR-7233).
///
/// Off the surface the normal is the direction between the point and its projection onto the
/// boundary (the gradient of the distance; exact for every shape). On the surface it is the
/// normal of the feature the point lies on (on a triangle mesh, of the triangle the projection
/// landed on); shapes that report no feature normal fall back to
/// the direction from the collider's center, then +Y.
/// The outward normal and signed distance from `point` to a shape placed at `pose` (ADR-7233).
pub(crate) fn surface_normal_and_distance_at(
    shape: &dyn rapier3d::parry::shape::Shape,
    pose: &rapier3d::math::Pose,
    point: Vec3,
) -> (Vec3, f32) {
    let q = to_rapier_vec3(point);
    let surface = shape.project_point(pose, q, false);
    let delta = point - from_rapier_vec3(surface.point);
    let length = delta.length();
    if length.is_finite() && length > ON_SURFACE {
        return if surface.is_inside {
            (-delta / length, -length)
        } else {
            (delta / length, length)
        };
    }
    // The projection names the sub-shape the feature belongs to (a mesh's triangle); a mesh picks
    // its face normal by it, so passing 0 would answer triangle 0's normal anywhere on the mesh.
    let (projection, feature) = shape.project_point_and_get_feature(pose, q);
    let local = pose.inverse_transform_point(q);
    let feature_normal = shape
        .feature_normal_at_point(projection.subshape, feature, local)
        .map(|n| {
            quat_rotate(
                crate::convert::from_rapier_rotation(pose.rotation),
                from_rapier_vec3(n),
            )
        })
        .filter(|n| n.is_finite() && n.length_squared() > 0.0);
    let center = from_rapier_vec3(pose.translation);
    let normal = feature_normal
        .or_else(|| (point - center).try_normalize())
        .unwrap_or(Vec3::Y)
        .normalize_or(Vec3::Y);
    let distance = if length.is_finite() { 0.0 } else { f32::NAN };
    (normal, distance)
}

fn surface_normal_and_distance(collider: &rapier3d::geometry::Collider, point: Vec3) -> (Vec3, f32) {
    surface_normal_and_distance_at(collider.shape(), collider.position(), point)
}
/// A ray origin deeper than this inside a shape started inside it (meters). An origin on the
/// surface (within this) keeps its time-of-impact-0 hit: a ray cast from a contact point still
/// touches that surface.
pub(crate) const INSIDE_START: f32 = 1.0e-3;
/// Whether `origin` lies deeper than [`INSIDE_START`] inside a shape placed at `pose`.
pub(crate) fn starts_inside_at(
    shape: &dyn rapier3d::parry::shape::Shape,
    pose: &rapier3d::math::Pose,
    origin: Vec3,
) -> bool {
    let (_, distance) = surface_normal_and_distance_at(shape, pose, origin);
    distance.is_finite() && distance < -INSIDE_START
}
/// Whether `origin` lies deeper than [`INSIDE_START`] inside `collider`.
pub(crate) fn starts_inside(collider: &rapier3d::geometry::Collider, origin: Vec3) -> bool {
    let (_, distance) = surface_normal_and_distance(collider, origin);
    distance.is_finite() && distance < -INSIDE_START
}
/// The outward normal of a face a ray leaves a shape by: the side of `normal` that points along
/// `dir`. Parry's hollow cast from inside reports that face with the normal turned back into the
/// shape (against the ray), which a ground probe would read as a floor under it (ADR-8801).
pub(crate) fn exit_normal(normal: Vec3, dir: Vec3) -> Vec3 {
    if normal.dot(dir) < 0.0 { -normal } else { normal }
}

impl PhysicsWorld {
    /// The group and geometry test of one collider for a query with `groups`, reading owner
    /// metadata from [`OwnStore`] directly: the collider the hit reports (a twin answers for its
    /// owner), or `None` when the query skips it.
    ///
    /// A twin is tested only by complex queries, a collider with a twin only by simple ones. A
    /// query-only collider (or the twin of one) passes when its layer bits meet the query mask,
    /// whatever its layer's collision row; every other collider passes rapier's own group test.
    /// With `exclude_sensors`, a collider whose owner is a sensor is skipped; a query-only
    /// collider and a twin carry rapier's sensor flag only to hide them from sensor-skipping
    /// sweeps, so the test reads the owner's role, not the flag of the collider hit.
    pub(crate) fn query_role_test_own(
        &self,
        store: &OwnStore,
        handle: ColliderHandle,
        collider: &OwnColliderRecord,
        groups: rapier3d::geometry::InteractionGroups,
        complex: bool,
        exclude_sensors: bool,
    ) -> Option<ColliderHandle> {
        let owner = match self.query_twins.get(&handle) {
            Some(&owner) => {
                if !complex {
                    return None;
                }
                owner
            }
            None => {
                if complex && self.twin_of.contains_key(&handle) {
                    return None;
                }
                handle
            }
        };
        if exclude_sensors
            && !self.query_only.contains_key(&owner)
            && store.collider(owner).is_some_and(|c| c.sensor)
        {
            return None;
        }
        let passes = match self.query_only.get(&owner) {
            Some(&category) => category & groups.filter.bits() != 0,
            None if owner == handle => collider.collision_groups.test(groups),
            None => store
                .collider(owner)
                .is_some_and(|c| c.collision_groups.test(groups)),
        };
        passes.then_some(owner)
    }
}

impl QueryOps for PhysicsWorld {
    fn ray_closest(
        &self,
        scope: &QueryScope<'_>,
        origin: Vec3,
        dir: Vec3,
        max_distance: f32,
    ) -> Option<RayHitRecord> {
        use super::phys_v2_query as q;
        q::with_query_index_for_scope(self, scope, |view| {
            q::ray_closest(view, scope, origin, dir, max_distance)
        })
    }

    fn ray_all(
        &self,
        scope: &QueryScope<'_>,
        origin: Vec3,
        dir: Vec3,
        max_distance: f32,
    ) -> Vec<RayHitRecord> {
        use super::phys_v2_query as q;
        q::with_query_index_for_scope(self, scope, |view| {
            q::ray_all(view, scope, origin, dir, max_distance)
        })
    }

    fn shape_cast(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
        dir: Vec3,
        max_distance: f32,
    ) -> ShapeQuery<Option<ShapeHitRecord>> {
        use super::phys_v2_query as q;
        q::with_query_index_for_scope(self, scope, |view| {
            q::shape_cast(view, scope, shape, pose, dir, max_distance)
        })
    }

    fn overlap_shape(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
    ) -> ShapeQuery<Vec<(ColliderId, Entity)>> {
        use super::phys_v2_query as q;
        q::with_query_index_for_scope(self, scope, |view| q::overlap_shape(view, scope, shape, pose))
    }

    fn overlap_box(&self, scope: &QueryScope<'_>, min: Vec3, max: Vec3) -> Vec<(ColliderId, Entity)> {
        use super::phys_v2_query as q;
        q::with_query_index_for_scope(self, scope, |view| q::overlap_box(view, scope, min, max))
    }

    fn closest_point(
        &self,
        scope: &QueryScope<'_>,
        point: Vec3,
        max_distance: f32,
    ) -> Option<PointHitRecord> {
        use super::phys_v2_query as q;
        q::with_query_index_for_scope(self, scope, |view| {
            q::closest_point(view, scope, point, max_distance)
        })
    }
}
/// Inclusive barycentric slack of [`heightfield_vertical_hit`] (fraction of a triangle): a ray on a
/// shared edge belongs to both triangles, whatever way their coordinates round.
const HEIGHTFIELD_EDGE_SLACK: f32 = 1.0e-5;
/// The nearest hit of a ray that is vertical in `field`'s frame, from the triangles of the 3 x 3
/// cells around it, with an inclusive barycentric test (ADR-8715). parry 0.31 tests only the one
/// cell its `cell_at_point` picks for such a ray, and that pick and the triangles' own edge
/// coordinates round apart: a ray exactly on a cell line (every simulation sample of a
/// grid-origin map, ADR-8179) missed about one time in four. `(time of impact, world normal
/// facing the ray)`; `None` off the field, over a removed cell, or outside `0..=max_toi`.
pub(crate) fn heightfield_vertical_hit(
    field: &rapier3d::parry::shape::HeightField,
    pose: &rapier3d::parry::math::Pose,
    ray: &Ray,
    max_toi: f32,
) -> Option<(f32, rapier3d::parry::math::Vector)> {
    let local = ray.inverse_transform_by(pose);
    let (o, d) = (local.origin, local.dir);
    if d.x != 0.0 || d.z != 0.0 || d.y == 0.0 {
        return None;
    }
    let half = field.scale() * 0.5;
    if o.x.abs() > half.x || o.z.abs() > half.z {
        return None;
    }
    let (i, j) = field.closest_cell_at_point(o);
    let mut best: Option<(f32, rapier3d::parry::math::Vector)> = None;
    for ci in i.saturating_sub(1)..=i + 1 {
        for cj in j.saturating_sub(1)..=j + 1 {
            let (first, second) = field.triangles_at(ci, cj);
            for tri in [first, second].into_iter().flatten() {
                let Some(y) = vertical_height(&tri, o.x, o.z) else {
                    continue;
                };
                let toi = (y - o.y) / d.y;
                if !(0.0..=max_toi).contains(&toi) || best.is_some_and(|(b, _)| b <= toi) {
                    continue;
                }
                let Some(n) = tri.normal() else {
                    continue;
                };
                let n = if n.dot(d) > 0.0 { -n } else { n };
                best = Some((toi, pose.transform_vector(n)));
            }
        }
    }
    best
}
/// The height of `tri` over `(x, z)`, if the point is inside its XZ projection (edges
/// included, with [`HEIGHTFIELD_EDGE_SLACK`]); `None` for a triangle seen edge-on from above.
fn vertical_height(tri: &rapier3d::parry::shape::Triangle, x: f32, z: f32) -> Option<f32> {
    let (a, b, c) = (tri.a, tri.b, tri.c);
    let area = (b.x - a.x) * (c.z - a.z) - (c.x - a.x) * (b.z - a.z);
    if area.abs() <= f32::EPSILON * (b.x - a.x).abs().max((c.z - a.z).abs()).max(1.0) {
        return None;
    }
    let wa = ((b.x - x) * (c.z - z) - (c.x - x) * (b.z - z)) / area;
    let wb = ((c.x - x) * (a.z - z) - (a.x - x) * (c.z - z)) / area;
    let wc = 1.0 - wa - wb;
    if wa < -HEIGHTFIELD_EDGE_SLACK || wb < -HEIGHTFIELD_EDGE_SLACK || wc < -HEIGHTFIELD_EDGE_SLACK {
        return None;
    }
    Some(wa * a.y + wb * b.y + wc * c.y)
}
