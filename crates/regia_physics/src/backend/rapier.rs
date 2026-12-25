// SPDX-License-Identifier: MPL-2.0
//! The rapier backend: the seam traits of [`crate::backend`] over [`PhysicsWorld`]'s rapier
//! sets and pipeline.
//!
//! Provenance: rapier3d public API (Apache-2.0), rapier.rs/docs — rigid-body and collider
//! builders, `PhysicsPipeline::step`, `QueryPipeline`; this module maps Regia plain types onto it.

use rapier3d::dynamics::{
    IntegrationParameters, MassProperties, RigidBodyBuilder, RigidBodyHandle, RigidBodyType,
};
use rapier3d::geometry::{ColliderHandle, Ray, SolverFlags};
#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
use rapier3d::parry::query::ShapeCastOptions;
use rapier3d::pipeline::{
    ActiveEvents, ActiveHooks, ContactModificationContext, PairFilterContext, PhysicsHooks, QueryFilterFlags,
};
use regia_core::math::det::{quat_mul, quat_rotate};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;

use super::{
    BodyDesc, BodyId, BodyOps, BodyState, ColliderId, EventSource, ImpulseOutcome, PointHitRecord, QueryOps,
    QueryScope, RayHitRecord, ShapeHitRecord, ShapeOps, ShapeQuery, StepOutcome, StepParams, WorldBackend,
};
use crate::components::{
    BodyKind, Collider as ColliderComp, ColliderRole, ColliderShape, Mass, RigidBody as BodyComp,
};
#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
use crate::convert::to_rapier_rotation;
use crate::convert::{from_rapier_pose, from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::events::{EventBuffer, RawEvent};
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
    let mut groups = layers.interaction_groups(&collider.layer);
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

/// Builds the complex query twin of `collider` (its `query_shape`): same offset, empty
/// collision and solver groups, zero density, no events, flagged as a rapier sensor so the
/// engine's sensor-skipping sweeps never see it (the facade's query predicate tests the
/// owner's role instead). `None` when there is no query shape,
/// the shape is invalid, or its bounds reach further than
/// [`regia_phys_core::body::MAX_QUERY_GEOMETRY_OVERHANG`] outside the bounds of `owner` (the
/// built simple collider, still at its body-relative offset): a query geometry far outside the
/// simple shape would be missed by every broad-phase cull built for the simple shape.
fn build_query_twin(
    collider: &ColliderComp,
    owner: &rapier3d::geometry::Collider,
) -> Option<rapier3d::geometry::Collider> {
    let query_shape = collider.query_shape.as_ref()?;
    let shared = shape_to_shared_shape(query_shape)?;
    let offset = to_rapier_pose(
        collider.offset.translation,
        quat_mul(collider.offset.rotation, shape_axis_rotation(query_shape)),
    );
    let twin = rapier3d::geometry::ColliderBuilder::new(shared)
        .position(offset)
        .sensor(true)
        .density(0.0)
        .collision_groups(rapier3d::geometry::InteractionGroups::none())
        .solver_groups(rapier3d::geometry::InteractionGroups::none())
        .active_events(ActiveEvents::empty())
        .build();
    let outer = owner.compute_aabb();
    let inner = twin.compute_aabb();
    let reach = regia_phys_core::body::MAX_QUERY_GEOMETRY_OVERHANG;
    let within = inner.mins.x >= outer.mins.x - reach
        && inner.mins.y >= outer.mins.y - reach
        && inner.mins.z >= outer.mins.z - reach
        && inner.maxs.x <= outer.maxs.x + reach
        && inner.maxs.y <= outer.maxs.y + reach
        && inner.maxs.z <= outer.maxs.z + reach;
    within.then_some(twin)
}

impl PhysicsWorld {
    /// Inserts a built collider against `body` and records the entity maps.
    fn insert_built_collider(
        &mut self,
        entity: Entity,
        body: RigidBodyHandle,
        collider: rapier3d::geometry::Collider,
    ) -> ColliderId {
        let handle = {
            let PhysicsWorld {
                bodies, colliders, ..
            } = self;
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            {
                colliders.insert_with_parent_for_facade(collider, body, bodies)
            }
            #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
            {
                colliders.insert_with_parent(collider, body, bodies)
            }
        };
        self.register_collider(handle, entity);
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            super::phys_v2::enqueue_wake_sleeping_dynamic(self);
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let sleepers: Vec<_> = self
                .bodies
                .iter()
                .filter(|(_, rb)| rb.is_dynamic() && rb.is_sleeping())
                .map(|(handle, _)| handle)
                .collect();
            for handle in sleepers {
                if let Some(rb) = self.bodies.get_mut(handle) {
                    rb.wake_up(true);
                }
            }
        }
    }

    fn step_world(&mut self, gravity: Vec3, params: StepParams) -> StepOutcome {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            super::phys_v2::step_world(self, gravity, params)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.step_rapier(gravity, params)
        }
    }
}

impl PhysicsWorld {
    /// One step of rapier's own pipeline, used when `phys_v2` is off or `rapier` is selected.
    #[cfg_attr(all(feature = "phys_v2", not(feature = "rapier")), allow(dead_code))]
    fn step_rapier(&mut self, gravity: Vec3, params: StepParams) -> StepOutcome {
        let integration = IntegrationParameters {
            dt: params.dt,
            num_solver_iterations: params.solver_iterations,
            max_ccd_substeps: params.ccd_substeps,
            ..Default::default()
        };
        let PhysicsWorld {
            pipeline,
            islands,
            broad_phase,
            narrow_phase,
            bodies,
            colliders,
            impulse_joints,
            multibody_joints,
            soft_bodies,
            ccd_solver,
            event_buffer,
            contact_filter,
            contact_pre_solve,
            ..
        } = self;
        let handler = StepEventHandler { buffer: event_buffer };
        let hooks = FacadePhysicsHooks {
            filter: contact_filter,
            pre_solve: contact_pre_solve,
        };
        let started = std::time::Instant::now();
        pipeline.step(
            to_rapier_vec3(gravity),
            &integration,
            islands,
            broad_phase,
            narrow_phase,
            bodies,
            colliders,
            impulse_joints,
            multibody_joints,
            soft_bodies,
            ccd_solver,
            &hooks,
            &handler,
        );
        StepOutcome {
            elapsed_secs: started.elapsed().as_secs_f64(),
            prediction_distance: integration.prediction_distance(),
            times: crate::execution::PhysicsStepTimes::default(),
        }
    }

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
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            for (_, collider) in self.colliders.untracked_mut().iter_mut() {
                collider.set_active_hooks(flags);
            }
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            for (_, collider) in self.colliders.iter_mut() {
                collider.set_active_hooks(flags);
            }
        }
    }
}

/// The facade's contact filter and pre-solve hooks as rapier's [`PhysicsHooks`]. With neither hook
/// installed it behaves exactly like rapier's `()` hooks, so the default path is unchanged.
struct FacadePhysicsHooks<'a> {
    filter: &'a Option<crate::world::ContactFilterHook>,
    pre_solve: &'a Option<crate::world::ContactPreSolveHook>,
}

impl PhysicsHooks for FacadePhysicsHooks<'_> {
    fn filter_contact_pair(&self, context: &PairFilterContext) -> Option<SolverFlags> {
        let Some(filter) = self.filter else {
            return Some(SolverFlags::COMPUTE_RIGID_IMPULSES);
        };
        let (Some(a), Some(b)) = (context.rigid_body1, context.rigid_body2) else {
            // A pair without two rigid bodies (a soft surface) keeps rapier's default.
            return Some(SolverFlags::COMPUTE_RIGID_IMPULSES);
        };
        if filter(a, b) {
            Some(SolverFlags::COMPUTE_RIGID_IMPULSES)
        } else {
            None
        }
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext) {
        let Some(pre_solve) = self.pre_solve else {
            return;
        };
        let (Some(a), Some(b)) = (context.rigid_body1, context.rigid_body2) else {
            return;
        };
        let Some(rigid) = context.rigid_mut() else {
            // A pair of two soft surfaces has no manifold: nothing to veto.
            return;
        };
        // A veto at any manifold point drops the whole contact (matching the core's pre-solve).
        let normal = *rigid.normal;
        let veto = rigid
            .solver_contacts
            .iter()
            .any(|c| !pre_solve(a, b, from_rapier_vec3(c.anchor1), from_rapier_vec3(normal)));
        if veto {
            rigid.solver_contacts.clear();
        }
    }
}

impl BodyOps for PhysicsWorld {
    fn insert_body(&mut self, entity: Entity, desc: BodyDesc<'_>, pose: (Vec3, Quat)) -> (BodyId, u32) {
        let (rb, substituted) = match desc {
            BodyDesc::Full { body, mass } => build_rapier_body(body, mass, pose),
            BodyDesc::Legacy(kind) => (
                RigidBodyBuilder::new(rapier_body_type(kind))
                    .pose(to_rapier_pose(pose.0, pose.1))
                    .can_sleep(true)
                    .sleeping(false)
                    .build(),
                0,
            ),
        };
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        let handle = {
            let h = self.bodies.insert_for_facade(rb);
            self.register_body(h, entity);
            super::phys_v2::enqueue_insert_body(self, h);
            h
        };
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        let handle = {
            let h = self.bodies.insert(rb);
            // Registers the entity maps, and lists a body created asleep for the sleep scan and
            // the first-step settle.
            self.register_body(h, entity);
            h
        };
        (BodyId::from_rapier(handle), substituted)
    }

    fn remove_body_id(&mut self, body: BodyId) {
        self.remove_body(body.to_handle());
    }

    fn body_is_dynamic(&self, body: BodyId) -> bool {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let state = self.backend.v2.read();
            state.is_body_dynamic_or_untracked(self, body.to_handle())
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.bodies.get(body.to_handle()).is_some_and(|b| b.is_dynamic())
        }
    }

    fn body_state(&self, body: BodyId) -> Option<BodyState> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let handle = body.to_handle();
            let v2 = self.backend.v2.read();
            let has_raw = self.bodies.has_pending_change_for(handle);
            if !has_raw && let Some(state) = v2.body_state_with_raw(body, None) {
                return Some(state);
            }
            self.bodies.with_untracked(|store| {
                let rb = store.set.get(handle)?;
                if let Some(state) =
                    v2.body_state_with_raw(body, has_raw.then_some((rb, store.get_written(handle))))
                {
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
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let rb = self.bodies.get(body.to_handle())?;
            let (translation, rotation) = from_rapier_pose(rb.position());
            Some(BodyState {
                is_dynamic: rb.is_dynamic(),
                is_kinematic: rb.is_kinematic(),
                translation,
                rotation,
                linear: from_rapier_vec3(rb.linvel()),
                angular: from_rapier_vec3(rb.angvel()),
            })
        }
    }

    fn set_next_kinematic_pose(&mut self, body: BodyId, translation: Vec3, rotation: Quat) {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            super::phys_v2::enqueue_set_kinematic_target(self, body.to_handle(), translation, rotation);
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            if let Some(rb) = self.bodies.get_mut(body.to_handle()) {
                rb.set_next_kinematic_translation(to_rapier_vec3(translation));
                rb.set_next_kinematic_rotation(to_rapier_rotation(rotation));
            }
        }
    }

    fn set_body_velocity(&mut self, body: BodyId, linear: Vec3, angular: Vec3) {
        if linear != Vec3::ZERO || angular != Vec3::ZERO {
            self.launch_start_asleep(body.to_handle());
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            super::phys_v2::enqueue_set_velocity(self, body.to_handle(), linear, angular);
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            if let Some(rb) = self.bodies.get_mut(body.to_handle()) {
                rb.set_linvel(to_rapier_vec3(linear), true);
                rb.set_angvel(to_rapier_vec3(angular), true);
            }
        }
    }

    fn set_body_force(&mut self, body: BodyId, force: Vec3, torque: Vec3) {
        if force != Vec3::ZERO || torque != Vec3::ZERO {
            self.launch_start_asleep(body.to_handle());
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            super::phys_v2::enqueue_set_force(self, body.to_handle(), force, torque);
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            if let Some(rb) = self.bodies.get_mut(body.to_handle()) {
                rb.reset_forces(true);
                rb.reset_torques(true);
                rb.add_force(to_rapier_vec3(force), true);
                rb.add_torque(to_rapier_vec3(torque), true);
            }
        }
    }

    fn apply_body_impulse(&mut self, body: BodyId, impulse: Vec3, torque_impulse: Vec3) -> ImpulseOutcome {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let outcome =
                super::phys_v2::enqueue_apply_impulse(self, body.to_handle(), impulse, torque_impulse);
            if outcome == ImpulseOutcome::Applied && (impulse != Vec3::ZERO || torque_impulse != Vec3::ZERO) {
                self.launch_start_asleep(body.to_handle());
            }
            outcome
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let Some(rb) = self.bodies.get_mut(body.to_handle()) else {
                return ImpulseOutcome::NoBody;
            };
            if !rb.is_dynamic() {
                return ImpulseOutcome::NotDynamic;
            }
            let launched = impulse != Vec3::ZERO || torque_impulse != Vec3::ZERO;
            rb.apply_impulse(to_rapier_vec3(impulse), true);
            rb.apply_torque_impulse(to_rapier_vec3(torque_impulse), true);
            if launched {
                self.launch_start_asleep(body.to_handle());
            }
            ImpulseOutcome::Applied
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
        let (builder, substituted) = build_rapier_collider(collider, layers)?;
        let mut built = builder.build();
        built.set_active_hooks(flags);
        let twin = if collider.query_shape.is_some() {
            let twin = build_query_twin(collider, &built);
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
        let id = self.insert_built_collider(entity, body.to_handle(), built);
        let handle = id.to_handle();
        if collider.effective_role() == Some(ColliderRole::QueryOnly) {
            let category = layers.interaction_groups(&collider.layer).memberships.bits();
            self.query_only.insert(handle, category);
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            self.backend.v2.write().mark_colliders_meta_dirty();
        }
        if let Some(twin) = twin {
            let twin_handle = {
                let PhysicsWorld {
                    bodies, colliders, ..
                } = self;
                #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
                {
                    colliders.insert_with_parent_for_facade(twin, body.to_handle(), bodies)
                }
                #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
                {
                    colliders.insert_with_parent(twin, body.to_handle(), bodies)
                }
            };
            self.query_twins.insert(twin_handle, handle);
            self.twin_of.insert(handle, twin_handle);
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        let shared = shape_to_shared_shape(shape)?;
        let builder = rapier3d::geometry::ColliderBuilder::new(shared);
        let mut built = builder.build();
        built.set_active_hooks(flags);
        Some(self.insert_built_collider(entity, body.to_handle(), built))
    }

    fn remove_collider_id(&mut self, collider: ColliderId) {
        self.remove_collider(collider.to_handle());
    }

    fn collider_parent(&self, collider: ColliderId) -> Option<BodyId> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.colliders.with_untracked(|colliders| {
                colliders
                    .get(collider.to_handle())
                    .and_then(|c| c.parent())
                    .map(BodyId::from_rapier)
            })
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.colliders
                .get(collider.to_handle())
                .and_then(|c| c.parent())
                .map(BodyId::from_rapier)
        }
    }
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// The largest closing speed along the contact normal over a pair's manifold points (m/s,
/// `>= 0`). Rapier reports a collision start from its narrow phase, which runs before the
/// solver, so the body velocities read here are the pre-solve ones. Each manifold normal points
/// from collider 1 toward collider 2, so `n · (v1 − v2)` is positive while the surfaces approach.
fn closing_speed(
    bodies: &rapier3d::dynamics::RigidBodySet,
    colliders: &rapier3d::geometry::ColliderSet,
    pair: &rapier3d::geometry::ContactPair,
) -> f32 {
    let (Some(co1), Some(co2)) = (colliders.get(pair.collider1), colliders.get(pair.collider2)) else {
        return 0.0;
    };
    let velocity = |co: &rapier3d::geometry::Collider, point| {
        co.parent()
            .and_then(|handle| bodies.get(handle))
            .map_or(rapier3d::math::Vector::ZERO, |rb| rb.velocity_at_point(point))
    };
    let mut best = 0.0f32;
    for manifold in pair.manifolds() {
        let normal = manifold.data.normal;
        // On a compound collider the manifold's points are in the touching child's frame, so the
        // child's pose goes between the point and the collider's pose.
        let pose1 = match manifold.subshape_pos1() {
            Some(child) => *co1.position() * *child,
            None => *co1.position(),
        };
        for point in &manifold.points {
            let world = pose1.transform_point(point.local_p1);
            let approach = normal.dot(velocity(co1, world) - velocity(co2, world));
            best = best.max(approach);
        }
    }
    best
}

/// Rapier `EventHandler` for one step: buffers collision and contact-force events.
pub(crate) struct StepEventHandler<'a> {
    /// Where events are buffered.
    pub buffer: &'a EventBuffer,
}

impl rapier3d::pipeline::EventHandler for StepEventHandler<'_> {
    fn handle_collision_event(
        &self,
        bodies: &rapier3d::dynamics::RigidBodySet,
        colliders: &rapier3d::geometry::ColliderSet,
        event: rapier3d::geometry::CollisionEvent,
        contact_pair: Option<&rapier3d::geometry::ContactPair>,
    ) {
        let (handle1, handle2) = match event {
            rapier3d::geometry::CollisionEvent::Started(h1, h2, _)
            | rapier3d::geometry::CollisionEvent::Stopped(h1, h2, _) => (h1, h2),
        };
        let closing_speed = match contact_pair {
            Some(pair) if event.started() => closing_speed(bodies, colliders, pair),
            _ => 0.0,
        };
        self.buffer.push(RawEvent::Pair {
            started: event.started(),
            a: ColliderId::from_rapier(handle1),
            b: ColliderId::from_rapier(handle2),
            closing_speed,
        });
    }

    fn handle_contact_force_event(
        &self,
        _dt: rapier3d::math::Real,
        _bodies: &rapier3d::dynamics::RigidBodySet,
        _colliders: &rapier3d::geometry::ColliderSet,
        contact_pair: &rapier3d::geometry::ContactPair,
        total_force_magnitude: rapier3d::math::Real,
    ) {
        self.buffer.push(RawEvent::Force {
            a: ColliderId::from_rapier(contact_pair.collider1),
            b: ColliderId::from_rapier(contact_pair.collider2),
            magnitude: total_force_magnitude,
        });
    }

    fn handle_soft_body_tear_event(
        &self,
        _soft_bodies: &rapier3d::dynamics::SoftBodySet,
        _event: &rapier3d::dynamics::SoftBodyTearEvent,
    ) {
        // Regia Engine does not simulate soft bodies (specs/15); nothing to report.
    }
}

impl EventSource for PhysicsWorld {
    fn drain_step_events(&self) -> Vec<RawEvent> {
        self.event_buffer.drain()
    }

    fn pair_participant(&self, collider: ColliderId) -> Option<(Entity, bool)> {
        self.event_participant(collider.to_handle())
    }

    fn collider_entity(&self, collider: ColliderId) -> Option<Entity> {
        self.entity_of_collider(collider.to_handle())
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
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
    /// Runs `f` with a query-pipeline view restricted by `scope`.
    ///
    /// A collider with no entity (a raw rapier collider inserted outside the ECS sync, a
    /// `destruction::add_fixed_box` wall, a destruction collider before its entity spawns) is
    /// never a candidate: every query reports entities, so such a collider closest to the query
    /// used to turn a single-hit query into a miss instead of letting the next collider answer
    /// (ADR-7417). The multi-hit queries already skipped it.
    #[cfg_attr(all(feature = "phys_v2", not(feature = "rapier")), allow(dead_code))]
    fn with_scope<T>(
        &self,
        scope: &QueryScope<'_>,
        f: impl FnOnce(&rapier3d::pipeline::QueryPipeline<'_>) -> T,
    ) -> T {
        let entity_allowed = |handle: ColliderHandle| -> bool {
            let Some(entity) = self.entity_of_collider(handle) else {
                return false;
            };
            (scope.allow)(entity)
        };
        let groups = match scope.layers {
            Some(layers) => layers.query_groups(scope.from_layer, scope.layer_mask),
            None => rapier3d::geometry::InteractionGroups::all(),
        };
        // Query-only colliders and complex twins carry empty collision groups and a rapier
        // sensor flag, so with any of them in the world the group and sensor tests move into
        // the predicate (`query_role_test`); without them the filter is the one every query
        // used before, bit for bit.
        let roles = !self.query_only.is_empty() || !self.query_twins.is_empty();
        let complex = scope.complex;
        let exclude_sensors = scope.exclude_sensors;
        let pred = move |handle: ColliderHandle, collider: &rapier3d::geometry::Collider| {
            if roles {
                match self.query_role_test(handle, collider, groups, complex, exclude_sensors) {
                    Some(owner) => entity_allowed(owner),
                    None => false,
                }
            } else {
                entity_allowed(handle)
            }
        };
        let predicate: &dyn Fn(rapier3d::geometry::ColliderHandle, &rapier3d::geometry::Collider) -> bool =
            &pred;
        let rapier_filter = rapier3d::pipeline::QueryFilter {
            flags: if scope.exclude_sensors && !roles {
                QueryFilterFlags::EXCLUDE_SENSORS
            } else {
                QueryFilterFlags::empty()
            },
            groups: if roles { None } else { Some(groups) },
            exclude_collider: None,
            exclude_rigid_body: None,
            predicate: Some(predicate),
        };
        let pipeline = self.query_pipeline(rapier_filter);
        f(&pipeline)
    }
}

impl PhysicsWorld {
    /// The group and geometry test of one collider for a query with `groups`: the collider the
    /// hit reports (a twin answers for its owner), or `None` when the query skips it.
    ///
    /// A twin is tested only by complex queries, a collider with a twin only by simple ones. A
    /// query-only collider (or the twin of one) passes when its layer bits meet the query mask,
    /// whatever its layer's collision row; every other collider passes rapier's own group test.
    /// With `exclude_sensors`, a collider whose owner is a sensor is skipped; a query-only
    /// collider and a twin carry rapier's sensor flag only to hide them from sensor-skipping
    /// sweeps, so the test reads the owner's role, not the flag of the collider hit.
    /// Same as [`Self::query_role_test`], reading owner metadata from `colliders` directly.
    pub(crate) fn query_role_test_in(
        &self,
        colliders: &rapier3d::geometry::ColliderSet,
        handle: ColliderHandle,
        collider: &rapier3d::geometry::Collider,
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
            && colliders.get(owner).is_some_and(|c| c.is_sensor())
        {
            return None;
        }
        let passes = match self.query_only.get(&owner) {
            Some(&category) => category & groups.filter.bits() != 0,
            None if owner == handle => collider.collision_groups().test(groups),
            None => colliders
                .get(owner)
                .is_some_and(|c| c.collision_groups().test(groups)),
        };
        passes.then_some(owner)
    }

    #[cfg_attr(all(feature = "phys_v2", not(feature = "rapier")), allow(dead_code))]
    fn query_role_test(
        &self,
        handle: ColliderHandle,
        collider: &rapier3d::geometry::Collider,
        groups: rapier3d::geometry::InteractionGroups,
        complex: bool,
        exclude_sensors: bool,
    ) -> Option<ColliderHandle> {
        self.query_role_test_in(
            &self.colliders,
            handle,
            collider,
            groups,
            complex,
            exclude_sensors,
        )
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
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            use super::phys_v2_query as q;
            q::with_query_index(self, |view| {
                q::ray_closest(view, scope, origin, dir, max_distance)
            })
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
            self.with_scope(scope, |pipeline| {
                let inside = |handle: ColliderHandle| {
                    pipeline
                        .colliders
                        .get(handle)
                        .is_some_and(|collider| starts_inside(collider, origin))
                };
                let mut best = pipeline.cast_ray_and_get_normal(&ray, max_distance, true);
                let mut exit = false;
                if best
                    .as_ref()
                    .is_some_and(|(handle, hit)| hit.time_of_impact <= INSIDE_START && inside(*handle))
                {
                    best = pipeline.cast_ray_and_get_normal(&ray, max_distance, false);
                    exit = best.as_ref().is_some_and(|(handle, _)| inside(*handle));
                }
                for (handle, toi, normal) in heightfield_line_hits(pipeline, &ray, max_distance) {
                    if best.as_ref().is_none_or(|(_, hit)| toi < hit.time_of_impact) {
                        best = Some((
                            handle,
                            rapier3d::parry::query::RayIntersection::new(
                                toi,
                                normal,
                                rapier3d::parry::shape::FeatureId::Unknown,
                            ),
                        ));
                        exit = false;
                    }
                }
                let (handle, hit) = best?;
                let mut normal = from_rapier_vec3(hit.normal);
                if exit {
                    normal = exit_normal(normal, dir);
                }
                let entity = self.entity_of_collider(self.query_owner(handle))?;
                Some(RayHitRecord {
                    collider: ColliderId::from_rapier(self.query_owner(handle)),
                    entity,
                    toi: hit.time_of_impact,
                    normal,
                })
            })
        }
    }

    fn ray_all(
        &self,
        scope: &QueryScope<'_>,
        origin: Vec3,
        dir: Vec3,
        max_distance: f32,
    ) -> Vec<RayHitRecord> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            use super::phys_v2_query as q;
            q::with_query_index(self, |view| q::ray_all(view, scope, origin, dir, max_distance))
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
            self.with_scope(scope, |pipeline| {
                let rescued = heightfield_line_hits(pipeline, &ray, max_distance)
                    .into_iter()
                    .map(|(handle, toi, normal)| {
                        (
                            handle,
                            rapier3d::parry::query::RayIntersection::new(
                                toi,
                                normal,
                                rapier3d::parry::shape::FeatureId::Unknown,
                            ),
                        )
                    });
                pipeline
                    .intersect_ray(ray, max_distance, true)
                    .map(|(handle, _collider, hit)| (handle, hit))
                    .chain(rescued)
                    .filter_map(|(handle, hit)| {
                        let entity = self.entity_of_collider(self.query_owner(handle))?;
                        let (hit, normal) = if hit.time_of_impact <= INSIDE_START
                            && let Some(collider) = pipeline.colliders.get(handle)
                            && starts_inside(collider, origin)
                        {
                            let exit = collider.shape().cast_ray_and_get_normal(
                                collider.position(),
                                &ray,
                                max_distance,
                                false,
                            )?;
                            (exit, exit_normal(from_rapier_vec3(exit.normal), dir))
                        } else {
                            (hit, from_rapier_vec3(hit.normal))
                        };
                        let point = origin + dir * hit.time_of_impact;
                        if !hit.time_of_impact.is_finite() || !normal.is_finite() || !point.is_finite() {
                            return None;
                        }
                        Some(RayHitRecord {
                            collider: ColliderId::from_rapier(self.query_owner(handle)),
                            entity,
                            toi: hit.time_of_impact,
                            normal,
                        })
                    })
                    .collect()
            })
        }
    }

    fn shape_cast(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
        dir: Vec3,
        max_distance: f32,
    ) -> ShapeQuery<Option<ShapeHitRecord>> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            use super::phys_v2_query as q;
            q::with_query_index(self, |view| {
                q::shape_cast(view, scope, shape, pose, dir, max_distance)
            })
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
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
            ShapeQuery::Done(self.with_scope(scope, |pipeline| {
                let (handle, hit) = pipeline.cast_shape(&rapier_pose, velocity, &*shared, options)?;
                let entity = self.entity_of_collider(self.query_owner(handle))?;
                Some(ShapeHitRecord {
                    entity,
                    point: from_rapier_vec3(hit.witness1),
                    normal: from_rapier_vec3(hit.normal1),
                    toi: hit.time_of_impact,
                })
            }))
        }
    }

    fn overlap_shape(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
    ) -> ShapeQuery<Vec<(ColliderId, Entity)>> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            use super::phys_v2_query as q;
            q::with_query_index(self, |view| q::overlap_shape(view, scope, shape, pose))
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let Some(shared) = shape_to_shared_shape(shape) else {
                return ShapeQuery::InvalidShape;
            };
            let axis_rot = shape_axis_rotation(shape);
            let rapier_pose = to_rapier_pose(pose.0, pose.1 * axis_rot);
            ShapeQuery::Done(self.with_scope(scope, |pipeline| {
                pipeline
                    .intersect_shape(rapier_pose, &*shared)
                    .filter_map(|(handle, _collider)| {
                        self.entity_of_collider(self.query_owner(handle))
                            .map(|e| (ColliderId::from_rapier(self.query_owner(handle)), e))
                    })
                    .collect()
            }))
        }
    }

    fn overlap_box(&self, scope: &QueryScope<'_>, min: Vec3, max: Vec3) -> Vec<(ColliderId, Entity)> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            use super::phys_v2_query as q;
            q::with_query_index(self, |view| q::overlap_box(view, scope, min, max))
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let aabb = rapier3d::parry::bounding_volume::Aabb::new(to_rapier_vec3(min), to_rapier_vec3(max));
            self.with_scope(scope, |pipeline| {
                pipeline
                    .intersect_aabb_conservative(aabb)
                    .filter_map(|(handle, _collider)| {
                        self.entity_of_collider(self.query_owner(handle))
                            .map(|e| (ColliderId::from_rapier(self.query_owner(handle)), e))
                    })
                    .collect()
            })
        }
    }

    fn closest_point(
        &self,
        scope: &QueryScope<'_>,
        point: Vec3,
        max_distance: f32,
    ) -> Option<PointHitRecord> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            use super::phys_v2_query as q;
            q::with_query_index(self, |view| q::closest_point(view, scope, point, max_distance))
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.with_scope(scope, |pipeline| {
                let (handle, projection) =
                    pipeline.project_point(to_rapier_vec3(point), max_distance, true)?;
                let entity = self.entity_of_collider(self.query_owner(handle))?;
                let collider = self.colliders.get(handle)?;
                let (normal, distance) = surface_normal_and_distance(collider, point);
                if !distance.is_finite() {
                    return None;
                }
                Some(PointHitRecord {
                    entity,
                    point: from_rapier_vec3(projection.point),
                    is_inside: projection.is_inside,
                    normal,
                    distance,
                })
            })
        }
    }
}

/// Inclusive barycentric slack of [`heightfield_vertical_hit`] (fraction of a triangle): a ray on a
/// shared edge belongs to both triangles, whatever way their coordinates round.
const HEIGHTFIELD_EDGE_SLACK: f32 = 1.0e-5;

/// Heightfield hits parry's own ray cast missed for a vertical ray (ADR-8715): for every
/// heightfield collider the ray's vertical line passes through (the pipeline's filter applies)
/// whose `cast_ray` reports nothing, [`heightfield_vertical_hit`]'s answer, as
/// `(collider, time of impact, world normal)`. Empty for a ray that is not exactly vertical, so
/// every other query is the pipeline's, bit for bit.
#[cfg_attr(all(feature = "phys_v2", not(feature = "rapier")), allow(dead_code))]
fn heightfield_line_hits(
    pipeline: &rapier3d::pipeline::QueryPipeline<'_>,
    ray: &Ray,
    max_toi: f32,
) -> Vec<(ColliderHandle, f32, rapier3d::parry::math::Vector)> {
    use rapier3d::parry::bounding_volume::Aabb;
    let (o, d) = (ray.origin, ray.dir);
    if d.x != 0.0 || d.z != 0.0 || d.y == 0.0 {
        return Vec::new();
    }
    // The vertical segment's box; `max_toi` may be infinite (an infinite box edge is fine, a
    // `0 * inf` would not be, so the box is built per axis).
    let (lo, hi) = if d.y < 0.0 {
        (o.y - max_toi, o.y)
    } else {
        (o.y, o.y + max_toi)
    };
    let aabb = Aabb::new(
        rapier3d::parry::math::Vector::new(o.x, lo, o.z),
        rapier3d::parry::math::Vector::new(o.x, hi, o.z),
    );
    let mut out = Vec::new();
    for (handle, collider) in pipeline.intersect_aabb_conservative(aabb) {
        let Some(field) = collider.shape().as_heightfield() else {
            continue;
        };
        if collider
            .shape()
            .cast_ray(collider.position(), ray, max_toi, true)
            .is_some()
        {
            continue;
        }
        if let Some((toi, normal)) = heightfield_vertical_hit(field, collider.position(), ray, max_toi) {
            out.push((handle, toi, normal));
        }
    }
    out
}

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
