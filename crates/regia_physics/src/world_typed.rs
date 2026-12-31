// SPDX-License-Identifier: MPL-2.0
//! Regia-typed world inspection and manipulation methods on [`PhysicsWorld`] (ADR-16908).
//!
//! Keeps all backend storage (`bodies`, `colliders`, `impulse_joints`, `multibody_joints`,
//! `islands`, `broad_phase`, `narrow_phase`) private behind glam/handle-typed operations.

use rapier3d::dynamics::RigidBodyType;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;

use crate::backend::{BodyOps, ShapeOps, StepParams, WorldBackend};
use crate::components::{BodyHandle, BodyKind, ColliderHandle, ColliderShape, JointHandle, LockedAxes};
use crate::convert::{
    from_rapier_pose, from_rapier_rotation, from_rapier_vec3, to_rapier_pose, to_rapier_vec3,
};
use crate::layers::LayerGroups;
use crate::typed::{
    BodyDescriptor, BodySnapshot, ColliderDescriptor, ColliderSnapshot, ContactPairSummary,
    IntersectionPairSummary, JointDescriptor, PhysicsAabb,
};
use crate::world::{MAX_CCD_SUBSTEPS, MAX_SOLVER_ITERATIONS, PhysicsWorld};

impl PhysicsWorld {
    // -----------------------------------------------------------------------
    // Counts, membership and handle listing
    // -----------------------------------------------------------------------

    /// Total number of rigid bodies in this world.
    #[must_use]
    pub fn body_count(&self) -> usize {
        self.bodies.len()
    }

    /// Total number of colliders in this world.
    #[must_use]
    pub fn collider_count(&self) -> usize {
        self.colliders.len()
    }

    /// Total number of impulse joints in this world.
    #[must_use]
    pub fn joint_count(&self) -> usize {
        self.impulse_joints.len()
    }

    /// Total number of multibody joints in this world.
    #[must_use]
    pub fn multibody_joint_count(&self) -> usize {
        self.multibody_joints.iter().count()
    }

    /// Returns `true` when `handle` names a live body in this world.
    #[must_use]
    pub fn contains_body(&self, handle: BodyHandle) -> bool {
        self.bodies.contains(handle.to_handle())
    }

    /// Returns `true` when `handle` names a live collider in this world.
    #[must_use]
    pub fn contains_collider(&self, handle: ColliderHandle) -> bool {
        self.colliders.contains(handle.to_handle())
    }

    /// Returns `true` when `handle` names a live impulse joint in this world.
    #[must_use]
    pub fn contains_joint(&self, handle: JointHandle) -> bool {
        self.impulse_joints.contains(handle.to_handle())
    }

    /// Number of awake dynamic bodies tracked by the island manager.
    #[must_use]
    pub fn active_body_count(&self) -> usize {
        self.islands.num_active_bodies()
    }

    /// Handles of all awake dynamic bodies tracked by the island manager.
    #[must_use]
    pub fn active_body_handles(&self) -> Vec<BodyHandle> {
        self.islands
            .active_bodies()
            .map(BodyHandle::from_rapier)
            .collect()
    }

    /// Number of distinct persistent islands currently holding dynamic bodies.
    #[must_use]
    pub fn active_island_count(&self) -> usize {
        self.dynamic_island_count()
    }

    /// Persistent island identifier for `handle`, if it is a dynamic body assigned to one.
    #[must_use]
    pub fn body_island_id(&self, handle: BodyHandle) -> Option<u32> {
        self.islands
            .persistent_island_of(&self.bodies, handle.to_handle())
    }

    /// All live body handles in this world.
    #[must_use]
    pub fn body_handles(&self) -> Vec<BodyHandle> {
        self.bodies
            .iter()
            .map(|(h, _)| BodyHandle::from_rapier(h))
            .collect()
    }

    /// All live collider handles in this world.
    #[must_use]
    pub fn collider_handles(&self) -> Vec<ColliderHandle> {
        self.colliders
            .iter()
            .map(|(h, _)| ColliderHandle::from_rapier(h))
            .collect()
    }

    /// All live impulse joint handles in this world.
    #[must_use]
    pub fn joint_handles(&self) -> Vec<JointHandle> {
        self.impulse_joints
            .iter()
            .map(|(h, _)| JointHandle::from_rapier(h))
            .collect()
    }

    /// The live body handle registered for `entity`, if any.
    #[must_use]
    pub fn body_handle_of_entity(&self, entity: Entity) -> Option<BodyHandle> {
        self.body_handle_of(entity).map(BodyHandle::from_rapier)
    }

    /// The live collider handle registered for `entity`, if any.
    #[must_use]
    pub fn collider_handle_of_entity(&self, entity: Entity) -> Option<ColliderHandle> {
        self.collider_handle_of(entity).map(ColliderHandle::from_rapier)
    }

    /// The live impulse joint handle registered for `entity`, if any.
    #[must_use]
    pub fn joint_handle_of_entity(&self, entity: Entity) -> Option<JointHandle> {
        self.joint_handles
            .get(&entity)
            .copied()
            .map(JointHandle::from_rapier)
    }

    // -----------------------------------------------------------------------
    // Body inspection
    // -----------------------------------------------------------------------

    /// Read-only snapshot of `handle`, or `None` when the body does not exist.
    #[must_use]
    pub fn body_snapshot(&self, handle: BodyHandle) -> Option<BodySnapshot> {
        self.bodies.get(handle.to_handle()).map(BodySnapshot::from_rapier)
    }

    /// World `(translation, rotation)` of `handle`, or `None` when absent.
    #[must_use]
    pub fn body_pose(&self, handle: BodyHandle) -> Option<(Vec3, Quat)> {
        self.bodies
            .get(handle.to_handle())
            .map(|rb| from_rapier_pose(rb.position()))
    }

    /// World `(linear_velocity, angular_velocity)` of `handle`, or `None` when absent.
    #[must_use]
    pub fn body_velocity(&self, handle: BodyHandle) -> Option<(Vec3, Vec3)> {
        self.bodies
            .get(handle.to_handle())
            .map(|rb| (from_rapier_vec3(rb.linvel()), from_rapier_vec3(rb.angvel())))
    }

    /// Velocity of `handle` at world point `point`, or `None` when absent.
    #[must_use]
    pub fn body_velocity_at_point(&self, handle: BodyHandle, point: Vec3) -> Option<Vec3> {
        self.bodies
            .get(handle.to_handle())
            .map(|rb| from_rapier_vec3(rb.velocity_at_point(to_rapier_vec3(point))))
    }

    /// Whether `handle` is sleeping, or `None` when absent.
    #[must_use]
    pub fn body_is_sleeping(&self, handle: BodyHandle) -> Option<bool> {
        self.bodies.get(handle.to_handle()).map(|rb| rb.is_sleeping())
    }

    /// Returns `true` when `handle` exists and is dynamic.
    #[must_use]
    pub fn body_is_dynamic(&self, handle: BodyHandle) -> bool {
        <Self as BodyOps>::body_is_dynamic(self, handle)
    }

    /// Returns `true` when `handle` exists and is static (fixed).
    #[must_use]
    pub fn body_is_fixed(&self, handle: BodyHandle) -> bool {
        self.bodies
            .get(handle.to_handle())
            .is_some_and(|rb| rb.is_fixed())
    }

    /// All colliders currently attached to `handle`.
    #[must_use]
    pub fn body_colliders(&self, handle: BodyHandle) -> Vec<ColliderHandle> {
        self.bodies
            .get(handle.to_handle())
            .map(|rb| {
                rb.colliders()
                    .iter()
                    .copied()
                    .map(ColliderHandle::from_rapier)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Total mechanical energy (kinetic + gravitational potential, in joules) across all dynamic
    /// bodies in this world under `gravity` and step length `dt`.
    #[must_use]
    pub fn total_mechanical_energy(&self, gravity: Vec3, dt: f32) -> f32 {
        let g = to_rapier_vec3(gravity);
        self.bodies
            .iter()
            .filter(|(_, b)| b.is_dynamic())
            .map(|(_, b)| b.kinetic_energy() + b.gravitational_potential_energy(dt, g))
            .sum()
    }

    /// Combined world-space AABB across every collider attached to `handle`, or `None` when the
    /// body is absent or has no colliders.
    #[must_use]
    pub fn body_aabb(&self, handle: BodyHandle) -> Option<PhysicsAabb> {
        let rb = self.bodies.get(handle.to_handle())?;
        let mut combined: Option<PhysicsAabb> = None;
        for &co_handle in rb.colliders() {
            if let Some(co) = self.colliders.get(co_handle) {
                let aabb = PhysicsAabb::from_rapier(co.compute_aabb());
                combined = Some(match combined {
                    Some(prev) => prev.merge(aabb),
                    None => aabb,
                });
            }
        }
        combined
    }

    // -----------------------------------------------------------------------
    // Collider & joint inspection
    // -----------------------------------------------------------------------

    /// Read-only snapshot of `handle`, or `None` when the collider does not exist.
    #[must_use]
    pub fn collider_snapshot(&self, handle: ColliderHandle) -> Option<ColliderSnapshot> {
        self.colliders
            .get(handle.to_handle())
            .map(ColliderSnapshot::from_rapier)
    }

    /// World-space AABB of `handle`, or `None` when absent.
    #[must_use]
    pub fn collider_aabb(&self, handle: ColliderHandle) -> Option<PhysicsAabb> {
        self.colliders
            .get(handle.to_handle())
            .map(|co| PhysicsAabb::from_rapier(co.compute_aabb()))
    }

    /// Owning rigid body of `handle`, if attached.
    #[must_use]
    pub fn collider_parent(&self, handle: ColliderHandle) -> Option<BodyHandle> {
        <Self as ShapeOps>::collider_parent(self, handle)
    }

    /// Extracts world-space triangles of `handle`'s convex hull(s) overlapping the box `[min, max]`
    /// into `out`. Returns `true` when at least one convex hull or compound hull was extracted,
    /// or `false` when the collider is absent or has no convex-hull geometry.
    pub fn collider_world_triangles(
        &self,
        handle: ColliderHandle,
        min: Vec3,
        max: Vec3,
        out: &mut Vec<[Vec3; 3]>,
    ) -> bool {
        let Some(collider) = self.colliders.get(handle.to_handle()) else {
            return false;
        };
        let position = collider.position();
        let shape = collider.shape();
        let mut hulls = 0usize;
        if let Some(hull) = shape.as_convex_polyhedron() {
            let (points, faces) = hull.to_trimesh();
            let world: Vec<Vec3> = points
                .iter()
                .map(|p| from_rapier_vec3(position.transform_point(*p)))
                .collect();
            push_overlapping_triangles(&world, &faces, min, max, out);
            hulls += 1;
        } else if let Some(compound) = shape.as_compound() {
            for (part, sub) in compound.shapes() {
                let Some(hull) = sub.as_convex_polyhedron() else {
                    continue;
                };
                let (points, faces) = hull.to_trimesh();
                let part_world = *position * *part;
                let world: Vec<Vec3> = points
                    .iter()
                    .map(|p| from_rapier_vec3(part_world.transform_point(*p)))
                    .collect();
                push_overlapping_triangles(&world, &faces, min, max, out);
                hulls += 1;
            }
        }
        hulls > 0
    }

    /// Returns the pair of rigid bodies connected by impulse joint `handle`.
    #[must_use]
    pub fn joint_bodies(&self, handle: JointHandle) -> Option<(BodyHandle, BodyHandle)> {
        self.impulse_joints.get(handle.to_handle()).map(|j| {
            (
                BodyHandle::from_rapier(j.body1()),
                BodyHandle::from_rapier(j.body2()),
            )
        })
    }

    /// Returns whether contacts between the two bodies connected by impulse joint `handle` are
    /// enabled, or `None` when the joint does not exist.
    #[must_use]
    pub fn joint_contacts_enabled(&self, handle: JointHandle) -> Option<bool> {
        self.impulse_joints
            .get(handle.to_handle())
            .map(|j| j.data.contacts_enabled())
    }

    // -----------------------------------------------------------------------
    // Direct creation, removal and mutation
    // -----------------------------------------------------------------------

    /// Creates a rigid body directly in this world from `desc` and returns its [`BodyHandle`].
    pub fn spawn_body(&mut self, desc: &BodyDescriptor) -> BodyHandle {
        let handle = self.bodies.insert(desc.to_rapier_body());
        BodyHandle::from_rapier(handle)
    }

    /// Creates a collider directly in this world from `desc`, optionally attached to `parent`.
    /// Returns `None` if `desc.shape` is invalid or `parent` does not exist.
    pub fn spawn_collider(
        &mut self,
        desc: &ColliderDescriptor,
        parent: Option<BodyHandle>,
    ) -> Option<ColliderHandle> {
        let collider = desc.to_rapier_collider()?;
        let handle = match parent {
            Some(body) => {
                let raw_body = body.to_handle();
                if !self.bodies.contains(raw_body) {
                    return None;
                }
                let PhysicsWorld {
                    ref mut bodies,
                    ref mut colliders,
                    ..
                } = *self;
                colliders.insert_with_parent(collider, raw_body, bodies)
            }
            None => self.colliders.insert(collider),
        };
        Some(ColliderHandle::from_rapier(handle))
    }

    /// Creates an impulse joint between `body_a` and `body_b` described by `desc`.
    /// Returns `None` if either body handle is invalid.
    pub fn create_joint(
        &mut self,
        body_a: BodyHandle,
        body_b: BodyHandle,
        desc: &JointDescriptor,
    ) -> Option<JointHandle> {
        let raw_a = body_a.to_handle();
        let raw_b = body_b.to_handle();
        let rot_a = from_rapier_rotation(self.bodies.get(raw_a)?.position().rotation);
        let rot_b = from_rapier_rotation(self.bodies.get(raw_b)?.position().rotation);
        let relative = Some(rot_b.inverse() * rot_a);
        let data = desc.to_rapier_joint(relative);
        let handle = self.impulse_joints.insert(raw_a, raw_b, data, desc.wake_up);
        Some(JointHandle::from_rapier(handle))
    }

    /// Creates a multibody (articulated) joint between `parent` and `child` described by `desc`.
    /// Returns `true` when the link was inserted (false when either body is invalid or a cycle
    /// would be created).
    pub fn create_multibody_joint(
        &mut self,
        parent: BodyHandle,
        child: BodyHandle,
        desc: &JointDescriptor,
    ) -> bool {
        let raw_parent = parent.to_handle();
        let raw_child = child.to_handle();
        let Some(rot_p) = self
            .bodies
            .get(raw_parent)
            .map(|b| from_rapier_rotation(b.position().rotation))
        else {
            return false;
        };
        let Some(rot_c) = self
            .bodies
            .get(raw_child)
            .map(|b| from_rapier_rotation(b.position().rotation))
        else {
            return false;
        };
        let data = desc.to_rapier_joint(Some(rot_c.inverse() * rot_p));
        self.multibody_joints
            .insert(raw_parent, raw_child, data, desc.wake_up)
            .is_some()
    }

    /// Removes an impulse joint from this world, returning `true` if it existed.
    pub fn remove_joint(&mut self, handle: JointHandle) -> bool {
        self.impulse_joints.remove(handle.to_handle(), true).is_some()
    }

    /// Sets the world pose of `handle`. Returns `true` when the body exists.
    pub fn set_body_pose(
        &mut self,
        handle: BodyHandle,
        translation: Vec3,
        rotation: Quat,
        wake_up: bool,
    ) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.set_position(to_rapier_pose(translation, rotation), wake_up);
        true
    }

    /// Sets the next kinematic target pose of `handle`. Returns `true` when the body exists.
    pub fn set_body_next_kinematic_pose(
        &mut self,
        handle: BodyHandle,
        translation: Vec3,
        rotation: Quat,
    ) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.set_next_kinematic_position(to_rapier_pose(translation, rotation));
        true
    }

    /// Switches `handle` to a velocity-based kinematic body and sets its linear and angular
    /// velocities directly. Returns `true` when the body exists.
    pub fn set_body_velocity_kinematic(
        &mut self,
        handle: BodyHandle,
        linear: Vec3,
        angular: Vec3,
        wake_up: bool,
    ) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.set_body_type(RigidBodyType::KinematicVelocityBased, wake_up);
        rb.set_linvel(to_rapier_vec3(linear), wake_up);
        rb.set_angvel(to_rapier_vec3(angular), wake_up);
        true
    }

    /// Sets the linear velocity of `handle` (m/s). Returns `true` when the body exists.
    pub fn set_body_linear_velocity(&mut self, handle: BodyHandle, velocity: Vec3, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.set_linvel(to_rapier_vec3(velocity), wake_up);
        true
    }

    /// Sets the angular velocity of `handle` (rad/s). Returns `true` when the body exists.
    pub fn set_body_angular_velocity(&mut self, handle: BodyHandle, velocity: Vec3, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.set_angvel(to_rapier_vec3(velocity), wake_up);
        true
    }

    /// Recomputes `handle`'s mass properties from its attached colliders and any additional mass.
    /// Returns `true` when the body exists.
    pub fn recompute_body_mass_properties(&mut self, handle: BodyHandle) -> bool {
        let PhysicsWorld {
            ref mut bodies,
            ref colliders,
            ..
        } = *self;
        let Some(rb) = bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.recompute_mass_properties_from_colliders(colliders);
        true
    }

    /// Applies a linear impulse (kg·m/s) to `handle`. Returns `true` when the body exists.
    pub fn apply_linear_impulse(&mut self, handle: BodyHandle, impulse: Vec3, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.apply_impulse(to_rapier_vec3(impulse), wake_up);
        true
    }

    /// Applies an angular impulse (kg·m²/s) to `handle`. Returns `true` when the body exists.
    pub fn apply_torque_impulse(&mut self, handle: BodyHandle, torque_impulse: Vec3, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.apply_torque_impulse(to_rapier_vec3(torque_impulse), wake_up);
        true
    }

    /// Applies a linear impulse (kg·m/s) at world point `point` to `handle`.
    pub fn apply_impulse_at_point(
        &mut self,
        handle: BodyHandle,
        impulse: Vec3,
        point: Vec3,
        wake_up: bool,
    ) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.apply_impulse_at_point(to_rapier_vec3(impulse), to_rapier_vec3(point), wake_up);
        true
    }

    /// Adds a world-space force (N) to `handle` for the next step.
    pub fn add_body_force(&mut self, handle: BodyHandle, force: Vec3, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.add_force(to_rapier_vec3(force), wake_up);
        true
    }

    /// Adds a world-space torque (N·m) to `handle` for the next step.
    pub fn add_body_torque(&mut self, handle: BodyHandle, torque: Vec3, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.add_torque(to_rapier_vec3(torque), wake_up);
        true
    }

    /// Wakes `handle` if it is sleeping.
    pub fn wake_body(&mut self, handle: BodyHandle, strong: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.wake_up(strong);
        true
    }

    /// Puts `handle` to sleep immediately.
    pub fn sleep_body(&mut self, handle: BodyHandle) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.sleep();
        true
    }

    /// Changes the motion kind (`Dynamic`, `Kinematic`, `Static`) of `handle`.
    pub fn set_body_kind(&mut self, handle: BodyHandle, kind: BodyKind, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        let target = match kind {
            BodyKind::Dynamic => RigidBodyType::Dynamic,
            BodyKind::Kinematic => RigidBodyType::KinematicPositionBased,
            BodyKind::Static => RigidBodyType::Fixed,
        };
        rb.set_body_type(target, wake_up);
        true
    }

    /// Updates per-axis motion locks on `handle`.
    pub fn set_body_locked_axes(&mut self, handle: BodyHandle, axes: LockedAxes, wake_up: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.set_locked_axes(axes.to_rapier(), wake_up);
        true
    }

    /// Enables or disables continuous collision detection on `handle`.
    pub fn set_body_ccd(&mut self, handle: BodyHandle, enabled: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.enable_ccd(enabled);
        true
    }

    /// Enables or disables simulation of `handle`.
    pub fn set_body_enabled(&mut self, handle: BodyHandle, enabled: bool) -> bool {
        let Some(rb) = self.bodies.get_mut(handle.to_handle()) else {
            return false;
        };
        rb.set_enabled(enabled);
        true
    }

    /// Replaces the shape of collider `handle`. Returns `false` if the collider does not exist or
    /// `shape` is invalid.
    pub fn set_collider_shape(&mut self, handle: ColliderHandle, shape: &ColliderShape) -> bool {
        let Some(shared) = crate::step::shape_to_shared_shape(shape) else {
            return false;
        };
        self.colliders.edit(handle.to_handle(), |co| co.set_shape(shared))
    }

    /// Replaces the shape of collider `handle` with an infinite half-space whose outward normal
    /// is `outward_normal`. Returns `false` if the collider does not exist or the normal is zero
    /// or non-finite.
    pub fn set_collider_halfspace(&mut self, handle: ColliderHandle, outward_normal: Vec3) -> bool {
        let Some(unit) = outward_normal.try_normalize() else {
            return false;
        };
        let shape = rapier3d::geometry::SharedShape::halfspace(to_rapier_vec3(unit));
        self.colliders.edit(handle.to_handle(), |co| co.set_shape(shape))
    }

    /// Sets the world pose of collider `handle`.
    pub fn set_collider_pose(&mut self, handle: ColliderHandle, translation: Vec3, rotation: Quat) -> bool {
        let pose = to_rapier_pose(translation, rotation);
        self.colliders
            .edit(handle.to_handle(), |co| co.set_position(pose))
    }

    /// Updates whether collider `handle` is a sensor.
    pub fn set_collider_sensor(&mut self, handle: ColliderHandle, sensor: bool) -> bool {
        self.colliders
            .edit(handle.to_handle(), |co| co.set_sensor(sensor))
    }

    /// Enables or disables collider `handle`.
    pub fn set_collider_enabled(&mut self, handle: ColliderHandle, enabled: bool) -> bool {
        self.colliders
            .edit(handle.to_handle(), |co| co.set_enabled(enabled))
    }

    /// Updates both collision and solver layer groups on collider `handle`.
    pub fn set_collider_collision_groups(&mut self, handle: ColliderHandle, groups: LayerGroups) -> bool {
        let raw = groups.to_rapier();
        self.colliders.edit(handle.to_handle(), |co| {
            co.set_collision_groups(raw);
            co.set_solver_groups(raw);
        })
    }

    /// Shifts every body and detached collider pose in the world by `-shift` (floating-origin
    /// rebase) and propagates updated body poses to attached colliders.
    pub fn shift_origin(&mut self, shift: Vec3) {
        if !shift.is_finite() || shift == Vec3::ZERO {
            return;
        }
        let delta = to_rapier_vec3(shift);
        for (_, body) in self.bodies.iter_mut() {
            let mut pose = *body.position();
            pose.translation -= delta;
            body.set_position(pose, false);
        }
        let PhysicsWorld {
            ref mut bodies,
            ref mut colliders,
            ..
        } = *self;
        bodies.propagate_modified_body_positions_to_colliders(colliders);
        for (_, collider) in colliders.iter_mut() {
            if collider.parent().is_none() {
                let mut pose = *collider.position();
                pose.translation -= delta;
                collider.set_position(pose);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Contact & intersection inspection
    // -----------------------------------------------------------------------

    /// Summaries of every touching contact pair of the last step.
    #[must_use]
    pub fn contact_pairs(&self) -> Vec<ContactPairSummary> {
        let mut out = Vec::new();
        for pair in self.all_contact_pair_refs() {
            let ha = ColliderHandle::from_rapier(pair.collider1);
            let hb = ColliderHandle::from_rapier(pair.collider2);
            let pose1 = pair.collider1_pose(self);
            let mut active = pair.active;
            let mut deepest = f32::INFINITY;
            let mut best_normal = Vec3::ZERO;
            let mut best_point = Vec3::ZERO;
            for manifold in pair.manifolds() {
                let normal = manifold.normal;
                for pt in manifold.points() {
                    if pt.dist <= 0.0 || pt.impulse > 0.0 {
                        active = true;
                        if pt.dist < deepest {
                            deepest = pt.dist;
                            best_normal = normal;
                            let local = match manifold.subshape1 {
                                Some((st, sr)) => st + sr * pt.local_p1,
                                None => pt.local_p1,
                            };
                            best_point = match pose1 {
                                Some((t, r)) => t + r * local,
                                None => local,
                            };
                        }
                    }
                }
            }
            out.push(ContactPairSummary {
                collider_a: ha,
                collider_b: hb,
                entity_a: self.entity_of_collider(ha),
                entity_b: self.entity_of_collider(hb),
                active,
                normal: best_normal,
                point: best_point,
                max_penetration: if deepest.is_finite() {
                    (-deepest).max(0.0)
                } else {
                    0.0
                },
                total_impulse: pair.total_impulse,
            });
        }
        out
    }

    /// Returns `true` when colliders `a` and `b` currently have at least one active contact point.
    #[must_use]
    pub fn has_active_contact(&self, a: ColliderHandle, b: ColliderHandle) -> bool {
        self.contact_pair(a.to_handle(), b.to_handle())
            .is_some_and(|pair| pair.active)
    }

    /// Count of contact pairs that currently have at least one active contact point.
    #[must_use]
    pub fn active_contact_pair_count(&self) -> usize {
        self.all_contact_pair_refs().filter(|pair| pair.active).count()
    }

    /// Sensor/solid collider pairs overlapping at the current poses, in a stable order.
    ///
    /// Covers every enabled sensor the last step knew about, whether or not anything subscribes to
    /// its trigger events. As with trigger events, a sensor that cannot move only senses dynamic
    /// bodies, and two sensors never sense each other.
    #[must_use]
    pub fn intersection_pairs(&self) -> Vec<IntersectionPairSummary> {
        crate::backend::phys_v2::sensed_pairs(self)
            .into_iter()
            .map(|(c1, c2)| {
                let ha = ColliderHandle::from_rapier(c1);
                let hb = ColliderHandle::from_rapier(c2);
                IntersectionPairSummary {
                    collider_a: ha,
                    collider_b: hb,
                    entity_a: self.entity_of_collider(ha),
                    entity_b: self.entity_of_collider(hb),
                }
            })
            .collect()
    }

    /// Steps the simulation directly with explicit solver iteration and CCD substep counts.
    pub fn step_simulation_with_params(
        &mut self,
        gravity: Vec3,
        dt: f32,
        solver_iterations: usize,
        ccd_substeps: usize,
    ) {
        let params = StepParams {
            dt,
            solver_iterations: solver_iterations.clamp(1, MAX_SOLVER_ITERATIONS),
            ccd_substeps: ccd_substeps.clamp(1, MAX_CCD_SUBSTEPS),
        };
        let _outcome = WorldBackend::step_world(self, gravity, params);
    }

    /// Steps the legacy rapier3d pipeline directly by `dt` seconds under `gravity`, bypassing the
    /// `phys_v2` backend when both are compiled in.
    ///
    /// Kept only for legacy cross-architecture parity pins until rapier is removed as a
    /// dependency (ADR-16908). New code should call [`PhysicsWorld::step_simulation`].
    #[deprecated(since = "0.9.6", note = "use `PhysicsWorld::step_simulation` (ADR-16908)")]
    pub fn step_rapier_simulation(&mut self, gravity: Vec3, dt: f32) {
        let settings = crate::world::PhysicsSettings::default();
        let integration = rapier3d::dynamics::IntegrationParameters {
            dt,
            num_solver_iterations: settings.solver_iterations.clamp(1, MAX_SOLVER_ITERATIONS),
            max_ccd_substeps: settings.ccd_substeps.clamp(1, MAX_CCD_SUBSTEPS),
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
            ..
        } = self;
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
            &(),
            &(),
        );
    }
}

/// Pushes triangles of `(points, faces)` whose bounding box overlaps `[min, max]` into `out`.
fn push_overlapping_triangles(
    points: &[Vec3],
    faces: &[[u32; 3]],
    min: Vec3,
    max: Vec3,
    out: &mut Vec<[Vec3; 3]>,
) {
    for &[i0, i1, i2] in faces {
        let (Some(&a), Some(&b), Some(&c)) = (
            points.get(i0 as usize),
            points.get(i1 as usize),
            points.get(i2 as usize),
        ) else {
            continue;
        };
        let tmin = a.min(b).min(c);
        let tmax = a.max(b).max(c);
        if tmax.x >= min.x
            && tmin.x <= max.x
            && tmax.y >= min.y
            && tmin.y <= max.y
            && tmax.z >= min.z
            && tmin.z <= max.z
        {
            out.push([a, b, c]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_world_spawn_query_step_and_remove() {
        let mut world = PhysicsWorld::default();
        let floor =
            world.spawn_body(&BodyDescriptor::static_body().with_translation(Vec3::new(0.0, -0.5, 0.0)));
        let floor_col = world
            .spawn_collider(&ColliderDescriptor::cuboid(20.0, 0.5, 20.0), Some(floor))
            .expect("floor collider");
        let ball = world.spawn_body(&BodyDescriptor::dynamic().with_translation(Vec3::new(0.0, 2.0, 0.0)));
        let ball_col = world
            .spawn_collider(&ColliderDescriptor::ball(0.5), Some(ball))
            .expect("ball collider");

        assert_eq!(world.body_count(), 2);
        assert_eq!(world.collider_count(), 2);
        assert!(world.contains_body(ball));
        assert!(world.contains_collider(ball_col));
        assert_eq!(world.collider_parent(floor_col), Some(floor));
        assert_eq!(world.body_colliders(ball), vec![ball_col]);

        for _ in 0..30 {
            world.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        }
        let snap = world.body_snapshot(ball).expect("ball snapshot");
        assert!(
            snap.translation.y < 2.0,
            "ball fell under gravity: {}",
            snap.translation.y
        );
        assert!(snap.is_dynamic());

        world.remove_body(ball);
        assert!(!world.contains_body(ball));
        assert!(!world.contains_collider(ball_col));
        assert_eq!(world.body_count(), 1);
    }

    #[test]
    fn typed_world_joint_holds_body() {
        let mut world = PhysicsWorld::default();
        let anchor = world.spawn_body(&BodyDescriptor::static_body());
        let bob = world.spawn_body(&BodyDescriptor::dynamic().with_translation(Vec3::new(0.0, 2.0, 0.0)));
        let _ = world
            .spawn_collider(&ColliderDescriptor::ball(0.25), Some(bob))
            .expect("bob collider");
        let joint = world
            .create_joint(
                anchor,
                bob,
                &JointDescriptor::fixed().with_local_anchor_a(Vec3::new(0.0, 2.0, 0.0)),
            )
            .expect("joint");
        assert!(world.contains_joint(joint));
        assert_eq!(world.joint_bodies(joint), Some((anchor, bob)));

        for _ in 0..30 {
            world.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        }
        let (pos, _) = world.body_pose(bob).expect("pose");
        assert!(pos.y > 1.8, "fixed joint held bob near y=2: {pos}");

        assert!(world.remove_joint(joint));
        assert!(!world.contains_joint(joint));
    }

    #[test]
    fn intersection_pairs_reports_a_sensor_overlap_without_event_subscribers() {
        let mut world = PhysicsWorld::default();
        let zone = world
            .spawn_collider(&ColliderDescriptor::cuboid(1.0, 1.0, 1.0).with_sensor(true), None)
            .expect("sensor collider");
        let ball = world.spawn_body(&BodyDescriptor::dynamic().with_gravity_scale(0.0));
        let ball_col = world
            .spawn_collider(&ColliderDescriptor::ball(0.25), Some(ball))
            .expect("ball collider");
        world.step_simulation(Vec3::ZERO, 1.0 / 60.0);

        let pairs = world.intersection_pairs();
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        let sides = [pairs[0].collider_a, pairs[0].collider_b];
        assert!(sides.contains(&zone) && sides.contains(&ball_col), "{pairs:?}");

        assert!(world.set_body_pose(ball, Vec3::new(10.0, 0.0, 0.0), Quat::IDENTITY, true));
        world.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        assert!(world.intersection_pairs().is_empty());
    }
}
