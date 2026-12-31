// SPDX-License-Identifier: MPL-2.0
//! Regia-owned physics descriptors, snapshots, bounds, and contact summaries (ADR-16908).
//!
//! All public signatures in `regia_physics` exchange only Regia math (`regia_core::math`),
//! generational handles (`BodyHandle`, `ColliderHandle`, `JointHandle`), and the types in this
//! module. Backend conversions remain crate-private.

use rapier3d::dynamics::{MassProperties, RigidBodyActivation, RigidBodyBuilder, RigidBodyType};
use rapier3d::geometry::ColliderBuilder;
use regia_core::math::det::quat_mul;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;

use crate::components::{
    ActiveEvents, BodyHandle, BodyKind, Collider, ColliderHandle, ColliderRole, ColliderShape, CombineRule,
    Joint, JointKind, LockedAxes, Mass, RigidBody,
};
use crate::convert::{
    from_rapier_pose, from_rapier_vec3, to_rapier_pose, to_rapier_rotation, to_rapier_vec3,
};
use crate::layers::LayerGroups;

// ---------------------------------------------------------------------------
// Axis-aligned bounding box
// ---------------------------------------------------------------------------

/// Axis-aligned bounding box in world space (`min <= max` per axis for valid boxes).
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[reflect(Default)]
pub struct PhysicsAabb {
    /// Minimum corner in world space.
    pub min: Vec3,
    /// Maximum corner in world space.
    pub max: Vec3,
}

impl PhysicsAabb {
    /// Constructs an AABB from minimum and maximum corners.
    #[must_use]
    pub const fn new(min: Vec3, max: Vec3) -> Self {
        Self { min, max }
    }

    /// Constructs an AABB centered at `center` with `half_extents`.
    #[must_use]
    pub fn from_center_half_extents(center: Vec3, half_extents: Vec3) -> Self {
        Self {
            min: center - half_extents,
            max: center + half_extents,
        }
    }

    /// Center point of the box.
    #[must_use]
    pub fn center(self) -> Vec3 {
        (self.min + self.max) * 0.5
    }

    /// Half-extents along each axis.
    #[must_use]
    pub fn half_extents(self) -> Vec3 {
        (self.max - self.min) * 0.5
    }

    /// Full extents along each axis (`max - min`).
    #[must_use]
    pub fn extents(self) -> Vec3 {
        self.max - self.min
    }

    /// Returns `true` when `point` lies inside or on the boundary of this box.
    #[must_use]
    pub fn contains_point(self, point: Vec3) -> bool {
        point.x >= self.min.x
            && point.x <= self.max.x
            && point.y >= self.min.y
            && point.y <= self.max.y
            && point.z >= self.min.z
            && point.z <= self.max.z
    }

    /// Returns `true` when this box overlaps `other` on all three axes.
    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        self.min.x <= other.max.x
            && self.max.x >= other.min.x
            && self.min.y <= other.max.y
            && self.max.y >= other.min.y
            && self.min.z <= other.max.z
            && self.max.z >= other.min.z
    }

    /// Returns the smallest AABB containing both `self` and `other`.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    /// Converts from the internal backend AABB (crate-private).
    pub(crate) fn from_rapier(aabb: rapier3d::parry::bounding_volume::Aabb) -> Self {
        Self {
            min: from_rapier_vec3(aabb.mins),
            max: from_rapier_vec3(aabb.maxs),
        }
    }
}

// ---------------------------------------------------------------------------
// Direct-world descriptors
// ---------------------------------------------------------------------------

/// Descriptor for creating a rigid body directly in [`PhysicsWorld`](crate::PhysicsWorld)
/// without going through ECS sync systems (ADR-16908).
#[derive(Debug, Clone, PartialEq)]
pub struct BodyDescriptor {
    /// Dynamic, kinematic or static motion kind.
    pub kind: BodyKind,
    /// Initial world translation (metres).
    pub translation: Vec3,
    /// Initial world rotation.
    pub rotation: Quat,
    /// Initial linear velocity (m/s).
    pub linear_velocity: Vec3,
    /// Initial angular velocity (rad/s).
    pub angular_velocity: Vec3,
    /// Linear damping factor.
    pub linear_damping: f32,
    /// Angular damping factor.
    pub angular_damping: f32,
    /// Gravity scale multiplier.
    pub gravity_scale: f32,
    /// Mass configuration (`Auto` from attached colliders or `Explicit`).
    pub mass: Mass,
    /// Continuous collision detection flag.
    pub ccd: bool,
    /// Whether the body may sleep when idle.
    pub can_sleep: bool,
    /// Whether the body starts asleep.
    pub start_asleep: bool,
    /// Per-axis translation and rotation locks.
    pub locked_axes: LockedAxes,
    /// Explicit extra mass added on top of collider-derived mass (kg; 0 disables).
    pub additional_mass: f32,
    /// Dominance group (`-127..=127`).
    pub dominance_group: i8,
    /// Whether the body participates in simulation.
    pub enabled: bool,
}

impl Default for BodyDescriptor {
    fn default() -> Self {
        Self {
            kind: BodyKind::Dynamic,
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
            mass: Mass::Auto,
            ccd: false,
            can_sleep: true,
            start_asleep: false,
            locked_axes: LockedAxes::FREE,
            additional_mass: 0.0,
            dominance_group: 0,
            enabled: true,
        }
    }
}

impl From<&RigidBody> for BodyDescriptor {
    fn from(body: &RigidBody) -> Self {
        Self {
            kind: body.kind,
            linear_damping: body.linear_damping,
            angular_damping: body.angular_damping,
            gravity_scale: body.gravity_scale,
            ccd: body.ccd,
            can_sleep: body.can_sleep,
            start_asleep: body.start_asleep,
            locked_axes: body.locked_axes,
            dominance_group: body.dominance_group,
            ..Self::default()
        }
    }
}

impl BodyDescriptor {
    /// Dynamic body descriptor with default properties.
    #[must_use]
    pub fn dynamic() -> Self {
        Self::default()
    }

    /// Kinematic (position-driven) body descriptor with default properties.
    #[must_use]
    pub fn kinematic() -> Self {
        Self {
            kind: BodyKind::Kinematic,
            ..Self::default()
        }
    }

    /// Static (fixed) body descriptor with default properties.
    #[must_use]
    pub fn static_body() -> Self {
        Self {
            kind: BodyKind::Static,
            ..Self::default()
        }
    }

    /// Sets the initial world translation.
    #[must_use]
    pub fn with_translation(mut self, translation: Vec3) -> Self {
        self.translation = translation;
        self
    }

    /// Sets the initial world rotation.
    #[must_use]
    pub fn with_rotation(mut self, rotation: Quat) -> Self {
        self.rotation = rotation;
        self
    }

    /// Sets both initial world translation and rotation.
    #[must_use]
    pub fn with_pose(mut self, translation: Vec3, rotation: Quat) -> Self {
        self.translation = translation;
        self.rotation = rotation;
        self
    }

    /// Sets the initial linear velocity (m/s).
    #[must_use]
    pub fn with_linear_velocity(mut self, velocity: Vec3) -> Self {
        self.linear_velocity = velocity;
        self
    }

    /// Sets the initial angular velocity (rad/s).
    #[must_use]
    pub fn with_angular_velocity(mut self, velocity: Vec3) -> Self {
        self.angular_velocity = velocity;
        self
    }

    /// Sets linear and angular damping.
    #[must_use]
    pub fn with_damping(mut self, linear: f32, angular: f32) -> Self {
        self.linear_damping = linear;
        self.angular_damping = angular;
        self
    }

    /// Sets the gravity scale multiplier.
    #[must_use]
    pub fn with_gravity_scale(mut self, scale: f32) -> Self {
        self.gravity_scale = scale;
        self
    }

    /// Sets the mass configuration.
    #[must_use]
    pub fn with_mass(mut self, mass: Mass) -> Self {
        self.mass = mass;
        self
    }

    /// Sets additional mass added on top of collider-derived mass (kg).
    #[must_use]
    pub fn with_additional_mass(mut self, mass: f32) -> Self {
        self.additional_mass = mass;
        self
    }

    /// Enables or disables continuous collision detection.
    #[must_use]
    pub fn with_ccd(mut self, ccd: bool) -> Self {
        self.ccd = ccd;
        self
    }

    /// Configures whether the body may sleep when idle.
    #[must_use]
    pub fn with_can_sleep(mut self, can_sleep: bool) -> Self {
        self.can_sleep = can_sleep;
        self
    }

    /// Configures whether the body spawns asleep.
    #[must_use]
    pub fn with_start_asleep(mut self, start_asleep: bool) -> Self {
        self.start_asleep = start_asleep;
        self
    }

    /// Sets per-axis translation/rotation locks.
    #[must_use]
    pub fn with_locked_axes(mut self, locked_axes: LockedAxes) -> Self {
        self.locked_axes = locked_axes;
        self
    }

    /// Sets the dominance group.
    #[must_use]
    pub fn with_dominance_group(mut self, group: i8) -> Self {
        self.dominance_group = group;
        self
    }

    /// Sets whether the body is enabled on spawn.
    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Builds the internal backend rigid body (crate-private).
    pub(crate) fn to_rapier_body(&self) -> rapier3d::dynamics::RigidBody {
        let mut builder = match self.kind {
            BodyKind::Dynamic => RigidBodyBuilder::dynamic(),
            BodyKind::Kinematic => RigidBodyBuilder::kinematic_position_based(),
            BodyKind::Static => RigidBodyBuilder::fixed(),
        };
        let translation = if self.translation.is_finite() {
            self.translation
        } else {
            Vec3::ZERO
        };
        let rotation = if self.rotation.is_finite() && self.rotation.length_squared() > 1.0e-12 {
            let len_sq = self.rotation.length_squared();
            if (len_sq - 1.0).abs() <= 1.0e-5 {
                self.rotation
            } else {
                self.rotation.normalize()
            }
        } else {
            Quat::IDENTITY
        };
        builder = builder
            .pose(to_rapier_pose(translation, rotation))
            .linvel(to_rapier_vec3(if self.linear_velocity.is_finite() {
                self.linear_velocity
            } else {
                Vec3::ZERO
            }))
            .angvel(to_rapier_vec3(if self.angular_velocity.is_finite() {
                self.angular_velocity
            } else {
                Vec3::ZERO
            }))
            .linear_damping(if self.linear_damping.is_finite() && self.linear_damping >= 0.0 {
                self.linear_damping
            } else {
                0.0
            })
            .angular_damping(
                if self.angular_damping.is_finite() && self.angular_damping >= 0.0 {
                    self.angular_damping
                } else {
                    0.0
                },
            )
            .gravity_scale(if self.gravity_scale.is_finite() {
                self.gravity_scale
            } else {
                1.0
            })
            .ccd_enabled(self.ccd)
            .can_sleep(self.can_sleep)
            .sleeping(self.start_asleep && self.can_sleep && self.kind == BodyKind::Dynamic)
            .locked_axes(self.locked_axes.to_rapier())
            .dominance_group(self.dominance_group)
            .enabled(self.enabled);

        if self.additional_mass.is_finite() && self.additional_mass > 0.0 {
            builder = builder.additional_mass(self.additional_mass);
        }

        if let Mass::Explicit {
            mass,
            center_of_mass,
            principal_inertia,
        } = self.mass
            && mass.is_finite()
            && mass > 0.0
            && center_of_mass.is_finite()
            && principal_inertia.is_finite()
            && principal_inertia.x > 0.0
            && principal_inertia.y > 0.0
            && principal_inertia.z > 0.0
        {
            builder = builder.additional_mass_properties(MassProperties::new(
                to_rapier_vec3(center_of_mass),
                mass,
                to_rapier_vec3(principal_inertia),
            ));
        }

        let mut rb = builder.build();
        if !self.can_sleep {
            rb.activation_mut().normalized_linear_threshold =
                RigidBodyActivation::cannot_sleep().normalized_linear_threshold;
        }
        rb
    }
}

/// Descriptor for creating a collider directly in [`PhysicsWorld`](crate::PhysicsWorld)
/// (ADR-16908).
#[derive(Debug, Clone, PartialEq)]
pub struct ColliderDescriptor {
    /// Geometry of the collider.
    pub shape: ColliderShape,
    /// Local (when attached to a body) or world (when detached) translation.
    pub translation: Vec3,
    /// Local or world rotation.
    pub rotation: Quat,
    /// Sensor flag (triggers overlaps without physical impulses).
    pub sensor: bool,
    /// Participation role (`Solid`, `Sensor`, or `QueryOnly`).
    pub role: ColliderRole,
    /// Friction coefficient.
    pub friction: f32,
    /// Restitution coefficient.
    pub restitution: f32,
    /// Density in kg/m³ (used when `mass` is `None`).
    pub density: f32,
    /// Optional explicit collider mass in kg (overrides `density` when set).
    pub mass: Option<f32>,
    /// Friction combine rule.
    pub friction_combine: CombineRule,
    /// Restitution combine rule.
    pub restitution_combine: CombineRule,
    /// Broadphase/contact collision layer groups.
    pub collision_groups: LayerGroups,
    /// Solver interaction groups.
    pub solver_groups: LayerGroups,
    /// Events emitted by this collider.
    pub active_events: ActiveEvents,
    /// Contact force threshold in newtons.
    pub contact_force_threshold: f32,
    /// Whether the collider is enabled.
    pub enabled: bool,
}

impl Default for ColliderDescriptor {
    fn default() -> Self {
        Self {
            shape: ColliderShape::default(),
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            sensor: false,
            role: ColliderRole::Solid,
            friction: 0.5,
            restitution: 0.0,
            density: 1.0,
            mass: None,
            friction_combine: CombineRule::default(),
            restitution_combine: CombineRule::default(),
            collision_groups: LayerGroups::ALL,
            solver_groups: LayerGroups::ALL,
            active_events: ActiveEvents::default(),
            contact_force_threshold: 0.0,
            enabled: true,
        }
    }
}

impl From<&Collider> for ColliderDescriptor {
    fn from(c: &Collider) -> Self {
        Self {
            shape: c.shape.clone(),
            translation: c.offset.translation,
            rotation: c.offset.rotation,
            sensor: c.sensor,
            role: c.role,
            friction: c.friction,
            restitution: c.restitution,
            density: c.density,
            friction_combine: c.friction_combine,
            restitution_combine: c.restitution_combine,
            active_events: c.active_events,
            contact_force_threshold: c.contact_force_threshold,
            ..Self::default()
        }
    }
}

impl ColliderDescriptor {
    /// Creates a descriptor for `shape` with default material properties.
    #[must_use]
    pub fn new(shape: ColliderShape) -> Self {
        Self {
            shape,
            ..Self::default()
        }
    }

    /// Axis-aligned box collider with half-extents `(hx, hy, hz)`.
    #[must_use]
    pub fn cuboid(hx: f32, hy: f32, hz: f32) -> Self {
        Self::new(ColliderShape::Box {
            half_extents: Vec3::new(hx, hy, hz),
        })
    }

    /// Sphere collider with `radius`.
    #[must_use]
    pub fn ball(radius: f32) -> Self {
        Self::new(ColliderShape::Sphere { radius })
    }

    /// +Y-aligned capsule collider with cylinder `half_height` and cap `radius`.
    #[must_use]
    pub fn capsule_y(half_height: f32, radius: f32) -> Self {
        Self::new(ColliderShape::Capsule {
            half_height,
            radius,
            axis: crate::components::ShapeAxis::Y,
        })
    }

    /// Sets the collider translation (local to parent body if attached, world otherwise).
    #[must_use]
    pub fn with_translation(mut self, translation: Vec3) -> Self {
        self.translation = translation;
        self
    }

    /// Sets the collider rotation.
    #[must_use]
    pub fn with_rotation(mut self, rotation: Quat) -> Self {
        self.rotation = rotation;
        self
    }

    /// Sets both translation and rotation.
    #[must_use]
    pub fn with_pose(mut self, translation: Vec3, rotation: Quat) -> Self {
        self.translation = translation;
        self.rotation = rotation;
        self
    }

    /// Marks the collider as a sensor volume.
    #[must_use]
    pub fn with_sensor(mut self, sensor: bool) -> Self {
        self.sensor = sensor;
        self
    }

    /// Sets friction coefficient.
    #[must_use]
    pub fn with_friction(mut self, friction: f32) -> Self {
        self.friction = friction;
        self
    }

    /// Sets restitution coefficient.
    #[must_use]
    pub fn with_restitution(mut self, restitution: f32) -> Self {
        self.restitution = restitution;
        self
    }

    /// Sets density in kg/m³.
    #[must_use]
    pub fn with_density(mut self, density: f32) -> Self {
        self.density = density;
        self.mass = None;
        self
    }

    /// Sets explicit collider mass in kg (overrides `density`).
    #[must_use]
    pub fn with_mass(mut self, mass: f32) -> Self {
        self.mass = Some(mass);
        self
    }

    /// Sets friction combine rule.
    #[must_use]
    pub fn with_friction_combine(mut self, rule: CombineRule) -> Self {
        self.friction_combine = rule;
        self
    }

    /// Sets restitution combine rule.
    #[must_use]
    pub fn with_restitution_combine(mut self, rule: CombineRule) -> Self {
        self.restitution_combine = rule;
        self
    }

    /// Sets collision and solver layer groups.
    #[must_use]
    pub fn with_collision_groups(mut self, groups: LayerGroups) -> Self {
        self.collision_groups = groups;
        self.solver_groups = groups;
        self
    }

    /// Sets whether the collider is enabled.
    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Builds the internal backend collider, returning `None` if the shape is invalid
    /// (crate-private).
    pub(crate) fn to_rapier_collider(&self) -> Option<rapier3d::geometry::Collider> {
        let shared = crate::step::shape_to_shared_shape(&self.shape)?;
        let translation = if self.translation.is_finite() {
            self.translation
        } else {
            Vec3::ZERO
        };
        let base_rot = if self.rotation.is_finite() && self.rotation.length_squared() > 1.0e-12 {
            let len_sq = self.rotation.length_squared();
            if (len_sq - 1.0).abs() <= 1.0e-5 {
                self.rotation
            } else {
                self.rotation.normalize()
            }
        } else {
            Quat::IDENTITY
        };
        let rot = quat_mul(base_rot, crate::step::shape_axis_rotation(&self.shape));
        let mut rapier_events = rapier3d::pipeline::ActiveEvents::empty();
        if self.active_events.collision {
            rapier_events |= rapier3d::pipeline::ActiveEvents::COLLISION_EVENTS;
        }
        if self.active_events.contact_force {
            rapier_events |= rapier3d::pipeline::ActiveEvents::CONTACT_FORCE_EVENTS;
        }
        let is_sensor = self.sensor || self.role == ColliderRole::Sensor;
        let collision_groups = if self.role == ColliderRole::QueryOnly {
            LayerGroups::NONE.to_rapier()
        } else {
            self.collision_groups.to_rapier()
        };
        let solver_groups = if self.role == ColliderRole::QueryOnly {
            LayerGroups::NONE.to_rapier()
        } else {
            self.solver_groups.to_rapier()
        };
        let mut builder = ColliderBuilder::new(shared)
            .position(to_rapier_pose(translation, rot))
            .sensor(is_sensor)
            .friction(if self.friction.is_finite() && self.friction >= 0.0 {
                self.friction
            } else {
                0.5
            })
            .restitution(if self.restitution.is_finite() && self.restitution >= 0.0 {
                self.restitution
            } else {
                0.0
            })
            .friction_combine_rule(self.friction_combine.to_rapier())
            .restitution_combine_rule(self.restitution_combine.to_rapier())
            .collision_groups(collision_groups)
            .solver_groups(solver_groups)
            .active_events(rapier_events)
            .contact_force_event_threshold(
                if self.contact_force_threshold.is_finite() && self.contact_force_threshold >= 0.0 {
                    self.contact_force_threshold
                } else {
                    0.0
                },
            )
            .enabled(self.enabled);
        builder = match self.mass {
            Some(m) if m.is_finite() && m >= 0.0 => builder.mass(m),
            _ => builder.density(if self.density.is_finite() && self.density >= 0.0 {
                self.density
            } else {
                1.0
            }),
        };
        Some(builder.build())
    }
}

/// Descriptor for creating an impulse or multibody joint directly in
/// [`PhysicsWorld`](crate::PhysicsWorld) (ADR-16908).
#[derive(Reflect, Debug, Clone, PartialEq)]
#[reflect(Default)]
pub struct JointDescriptor {
    /// Constraint kind (fixed, revolute, prismatic, spherical, distance, or swing-twist).
    pub kind: JointKind,
    /// Local anchor on the first body (metres).
    pub local_anchor_a: Vec3,
    /// Local anchor on the second body (metres).
    pub local_anchor_b: Vec3,
    /// Local frame basis on the first body (applied to fixed joints and custom frames).
    pub local_basis_a: Quat,
    /// Local frame basis on the second body.
    pub local_basis_b: Quat,
    /// Whether the two jointed bodies collide with each other.
    pub contacts_enabled: bool,
    /// Whether creating the joint wakes both bodies.
    pub wake_up: bool,
}

impl Default for JointDescriptor {
    fn default() -> Self {
        Self {
            kind: JointKind::Fixed,
            local_anchor_a: Vec3::ZERO,
            local_anchor_b: Vec3::ZERO,
            local_basis_a: Quat::IDENTITY,
            local_basis_b: Quat::IDENTITY,
            contacts_enabled: true,
            wake_up: true,
        }
    }
}

impl From<&Joint> for JointDescriptor {
    fn from(joint: &Joint) -> Self {
        Self {
            kind: joint.kind.clone(),
            local_anchor_a: joint.anchor,
            local_anchor_b: joint.connected_anchor,
            ..Self::default()
        }
    }
}

impl JointDescriptor {
    /// Fixed (weld) joint descriptor.
    #[must_use]
    pub fn fixed() -> Self {
        Self::default()
    }

    /// Revolute (hinge) joint around `axis` in the first body's local frame.
    #[must_use]
    pub fn revolute(axis: Vec3) -> Self {
        Self {
            kind: JointKind::Revolute {
                axis,
                limits: None,
                motor: None,
            },
            ..Self::default()
        }
    }

    /// Revolute (hinge) joint around `axis` with angular limits `[min, max]` in radians.
    #[must_use]
    pub fn revolute_limited(axis: Vec3, min: f32, max: f32) -> Self {
        Self {
            kind: JointKind::Revolute {
                axis,
                limits: Some((min, max)),
                motor: None,
            },
            ..Self::default()
        }
    }

    /// Prismatic (slider) joint along `axis` in the first body's local frame.
    #[must_use]
    pub fn prismatic(axis: Vec3) -> Self {
        Self {
            kind: JointKind::Prismatic {
                axis,
                limits: None,
                motor: None,
            },
            ..Self::default()
        }
    }

    /// Spherical (ball) joint with optional cone limit in radians.
    #[must_use]
    pub fn spherical(cone_limit: Option<f32>) -> Self {
        Self {
            kind: JointKind::Spherical { cone_limit },
            ..Self::default()
        }
    }

    /// Distance constraint keeping anchors within `[min, max]` metres.
    #[must_use]
    pub fn distance(min: f32, max: f32) -> Self {
        Self {
            kind: JointKind::Distance { min, max },
            ..Self::default()
        }
    }

    /// Sets the local anchor on body A.
    #[must_use]
    pub fn with_local_anchor_a(mut self, anchor: Vec3) -> Self {
        self.local_anchor_a = anchor;
        self
    }

    /// Sets the local anchor on body B.
    #[must_use]
    pub fn with_local_anchor_b(mut self, anchor: Vec3) -> Self {
        self.local_anchor_b = anchor;
        self
    }

    /// Sets both local anchors `(anchor_a, anchor_b)`.
    #[must_use]
    pub fn with_anchors(mut self, anchor_a: Vec3, anchor_b: Vec3) -> Self {
        self.local_anchor_a = anchor_a;
        self.local_anchor_b = anchor_b;
        self
    }

    /// Sets the local basis rotation on body A.
    #[must_use]
    pub fn with_local_basis_a(mut self, basis: Quat) -> Self {
        self.local_basis_a = basis;
        self
    }

    /// Sets the local basis rotation on body B.
    #[must_use]
    pub fn with_local_basis_b(mut self, basis: Quat) -> Self {
        self.local_basis_b = basis;
        self
    }

    /// Controls whether the two jointed bodies collide with each other.
    #[must_use]
    pub fn with_contacts_enabled(mut self, enabled: bool) -> Self {
        self.contacts_enabled = enabled;
        self
    }

    /// Controls whether creating the joint wakes both bodies.
    #[must_use]
    pub fn with_wake_up(mut self, wake_up: bool) -> Self {
        self.wake_up = wake_up;
        self
    }

    /// Builds the internal backend joint (crate-private).
    pub(crate) fn to_rapier_joint(&self, relative: Option<Quat>) -> rapier3d::dynamics::GenericJoint {
        let component = Joint {
            kind: self.kind.clone(),
            connected: Entity::PLACEHOLDER,
            anchor: self.local_anchor_a,
            connected_anchor: self.local_anchor_b,
            break_force: 0.0,
        };
        let (mut data, _) = crate::backend::rapier_joints::build_joint_data(&component, relative);
        if matches!(self.kind, JointKind::Fixed) {
            if self.local_basis_a.is_finite() && self.local_basis_a.length_squared() > 1.0e-12 {
                data.set_local_frame1(rapier3d::math::Pose::from_parts(
                    to_rapier_vec3(if self.local_anchor_a.is_finite() {
                        self.local_anchor_a
                    } else {
                        Vec3::ZERO
                    }),
                    to_rapier_rotation(self.local_basis_a.normalize()),
                ));
            }
            if self.local_basis_b.is_finite() && self.local_basis_b.length_squared() > 1.0e-12 {
                data.set_local_frame2(rapier3d::math::Pose::from_parts(
                    to_rapier_vec3(if self.local_anchor_b.is_finite() {
                        self.local_anchor_b
                    } else {
                        Vec3::ZERO
                    }),
                    to_rapier_rotation(self.local_basis_b.normalize()),
                ));
            }
        }
        data.set_contacts_enabled(self.contacts_enabled);
        data
    }
}

// ---------------------------------------------------------------------------
// Read-only world snapshots and contact summaries
// ---------------------------------------------------------------------------

/// Read-only snapshot of a rigid body in [`PhysicsWorld`](crate::PhysicsWorld) (ADR-16908).
#[derive(Reflect, Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[reflect(Default)]
pub struct BodySnapshot {
    /// Motion kind (`Dynamic`, `Kinematic`, or `Static`).
    pub kind: BodyKind,
    /// World translation of the body origin (metres).
    pub translation: Vec3,
    /// World rotation of the body.
    pub rotation: Quat,
    /// World center of mass (metres).
    pub center_of_mass: Vec3,
    /// Linear velocity of the center of mass (m/s).
    pub linear_velocity: Vec3,
    /// Angular velocity (rad/s).
    pub angular_velocity: Vec3,
    /// Body mass in kg (0 for static/kinematic bodies).
    pub mass: f32,
    /// Inverse mass in 1/kg (0 for static/kinematic bodies).
    pub inverse_mass: f32,
    /// Whether the body is currently sleeping.
    pub sleeping: bool,
    /// Whether the body is allowed to go to sleep when idle.
    pub can_sleep: bool,
    /// Whether the body is enabled.
    pub enabled: bool,
    /// Whether continuous collision detection is enabled.
    pub ccd: bool,
    /// Gravity scale multiplier.
    pub gravity_scale: f32,
    /// Linear damping.
    pub linear_damping: f32,
    /// Angular damping.
    pub angular_damping: f32,
    /// Dominance group.
    pub dominance_group: i8,
    /// Per-axis motion locks.
    pub locked_axes: LockedAxes,
}

impl Default for BodySnapshot {
    fn default() -> Self {
        Self {
            kind: BodyKind::Dynamic,
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            center_of_mass: Vec3::ZERO,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            mass: 0.0,
            inverse_mass: 0.0,
            sleeping: false,
            can_sleep: true,
            enabled: true,
            ccd: false,
            gravity_scale: 1.0,
            linear_damping: 0.0,
            angular_damping: 0.0,
            dominance_group: 0,
            locked_axes: LockedAxes::FREE,
        }
    }
}

impl BodySnapshot {
    /// Rigid-body velocity at world `point`: `linear_velocity + angular_velocity × (point - center_of_mass)`.
    #[must_use]
    pub fn velocity_at_point(&self, point: Vec3) -> Vec3 {
        self.linear_velocity + self.angular_velocity.cross(point - self.center_of_mass)
    }

    /// Returns `true` for a dynamic body.
    #[must_use]
    pub const fn is_dynamic(&self) -> bool {
        matches!(self.kind, BodyKind::Dynamic)
    }

    /// Returns `true` for a kinematic body.
    #[must_use]
    pub const fn is_kinematic(&self) -> bool {
        matches!(self.kind, BodyKind::Kinematic)
    }

    /// Returns `true` for a static (fixed) body.
    #[must_use]
    pub const fn is_static(&self) -> bool {
        matches!(self.kind, BodyKind::Static)
    }

    /// Builds a snapshot from an internal backend rigid body (crate-private).
    pub(crate) fn from_rapier(rb: &rapier3d::dynamics::RigidBody) -> Self {
        let (translation, rotation) = from_rapier_pose(rb.position());
        let kind = match rb.body_type() {
            RigidBodyType::Dynamic => BodyKind::Dynamic,
            RigidBodyType::Fixed => BodyKind::Static,
            // A soft-body frame follows its soft body rather than forces, so it reads as kinematic,
            // the same way the core step maps it.
            RigidBodyType::KinematicPositionBased
            | RigidBodyType::KinematicVelocityBased
            | RigidBodyType::SoftFrame => BodyKind::Kinematic,
        };
        // Rapier keeps collider mass on static and kinematic bodies; the solver treats both as
        // immovable, which is what a snapshot reports.
        let (mass, inverse_mass) = if rb.is_dynamic() {
            (rb.mass(), rb.mass_properties().local_mprops.inv_mass)
        } else {
            (0.0, 0.0)
        };
        Self {
            kind,
            translation,
            rotation,
            center_of_mass: from_rapier_vec3(rb.center_of_mass()),
            linear_velocity: from_rapier_vec3(rb.linvel()),
            angular_velocity: from_rapier_vec3(rb.angvel()),
            mass,
            inverse_mass,
            sleeping: rb.is_sleeping(),
            can_sleep: rb.activation().normalized_linear_threshold >= 0.0,
            enabled: rb.is_enabled(),
            ccd: rb.is_ccd_enabled(),
            gravity_scale: rb.gravity_scale(),
            linear_damping: rb.linear_damping(),
            angular_damping: rb.angular_damping(),
            dominance_group: rb.dominance_group(),
            locked_axes: LockedAxes::from_rapier(rb.locked_axes()),
        }
    }
}

/// Read-only snapshot of a collider in [`PhysicsWorld`](crate::PhysicsWorld) (ADR-16908).
#[derive(Reflect, Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[reflect(Default)]
pub struct ColliderSnapshot {
    /// Owning rigid body, if attached.
    pub parent: Option<BodyHandle>,
    /// Translation relative to the parent body, if attached.
    pub local_translation: Option<Vec3>,
    /// World translation of the collider (metres).
    pub translation: Vec3,
    /// World rotation of the collider.
    pub rotation: Quat,
    /// World-space axis-aligned bounding box.
    pub aabb: PhysicsAabb,
    /// Whether this collider is a sensor volume.
    pub sensor: bool,
    /// Whether this collider is enabled.
    pub enabled: bool,
    /// Friction coefficient.
    pub friction: f32,
    /// Restitution coefficient.
    pub restitution: f32,
    /// Density in kg/m³.
    pub density: f32,
    /// Contact force event threshold in newtons.
    pub contact_force_threshold: f32,
    /// Collision layer groups.
    pub collision_groups: LayerGroups,
    /// Solver layer groups.
    pub solver_groups: LayerGroups,
}

impl Default for ColliderSnapshot {
    fn default() -> Self {
        Self {
            parent: None,
            local_translation: None,
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            aabb: PhysicsAabb::default(),
            sensor: false,
            enabled: true,
            friction: 0.5,
            restitution: 0.0,
            density: 1.0,
            contact_force_threshold: 0.0,
            collision_groups: LayerGroups::ALL,
            solver_groups: LayerGroups::ALL,
        }
    }
}

impl ColliderSnapshot {
    /// Builds a snapshot from an internal backend collider (crate-private).
    pub(crate) fn from_rapier(co: &rapier3d::geometry::Collider) -> Self {
        let (translation, rotation) = from_rapier_pose(co.position());
        Self {
            parent: co.parent().map(BodyHandle::from_rapier),
            local_translation: co.position_wrt_parent().map(|p| from_rapier_vec3(p.translation)),
            translation,
            rotation,
            aabb: PhysicsAabb::from_rapier(co.compute_aabb()),
            sensor: co.is_sensor(),
            enabled: co.is_enabled(),
            friction: co.friction(),
            restitution: co.restitution(),
            density: co.density(),
            contact_force_threshold: co.contact_force_event_threshold(),
            collision_groups: LayerGroups::from_rapier(co.collision_groups()),
            solver_groups: LayerGroups::from_rapier(co.solver_groups()),
        }
    }
}

/// Summary of one contact pair observed in [`PhysicsWorld`](crate::PhysicsWorld) (ADR-16908).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContactPairSummary {
    /// First collider handle.
    pub collider_a: ColliderHandle,
    /// Second collider handle.
    pub collider_b: ColliderHandle,
    /// Entity owning `collider_a`, if registered.
    pub entity_a: Option<Entity>,
    /// Entity owning `collider_b`, if registered.
    pub entity_b: Option<Entity>,
    /// `true` when at least one active contact point exists in the pair.
    pub active: bool,
    /// World contact normal from `collider_a` toward `collider_b` (zero when inactive).
    pub normal: Vec3,
    /// Representative world contact point (midpoint of deepest contact; zero when inactive).
    pub point: Vec3,
    /// Maximum penetration depth across active contacts (`>= 0.0`).
    pub max_penetration: f32,
    /// Total normal impulse across active contacts (N·s).
    pub total_impulse: f32,
}

/// Summary of one sensor/trigger intersection pair observed in
/// [`PhysicsWorld`](crate::PhysicsWorld) (ADR-16908).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntersectionPairSummary {
    /// First collider handle.
    pub collider_a: ColliderHandle,
    /// Second collider handle.
    pub collider_b: ColliderHandle,
    /// Entity owning `collider_a`, if registered.
    pub entity_a: Option<Entity>,
    /// Entity owning `collider_b`, if registered.
    pub entity_b: Option<Entity>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aabb_geometry_and_serde_round_trip() {
        let a = PhysicsAabb::from_center_half_extents(Vec3::new(1.0, 2.0, 3.0), Vec3::splat(0.5));
        let b = PhysicsAabb::new(Vec3::new(1.2, 2.2, 3.2), Vec3::new(3.0, 4.0, 5.0));
        assert_eq!(a.center(), Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(a.half_extents(), Vec3::splat(0.5));
        assert_eq!(a.extents(), Vec3::ONE);
        assert!(a.contains_point(Vec3::new(1.0, 2.0, 3.0)));
        assert!(!a.contains_point(Vec3::new(5.0, 2.0, 3.0)));
        assert!(a.intersects(b));
        let merged = a.merge(b);
        assert_eq!(merged.min, a.min);
        assert_eq!(merged.max, b.max);

        let text = ron::to_string(&a).expect("serialize aabb");
        let parsed: PhysicsAabb = ron::from_str(&text).expect("deserialize aabb");
        assert_eq!(parsed, a);
    }

    #[test]
    fn body_snapshot_velocity_at_point() {
        let snap = BodySnapshot {
            center_of_mass: Vec3::new(0.0, 1.0, 0.0),
            linear_velocity: Vec3::new(2.0, 0.0, 0.0),
            angular_velocity: Vec3::new(0.0, 0.0, 1.0),
            ..BodySnapshot::default()
        };
        let v = snap.velocity_at_point(Vec3::new(0.0, 2.0, 0.0));
        assert!((v - Vec3::new(1.0, 0.0, 0.0)).length() < 1e-6);
    }

    #[test]
    fn descriptors_build_valid_backend_objects() {
        let rb = BodyDescriptor::dynamic()
            .with_translation(Vec3::new(1.0, 2.0, 3.0))
            .with_linear_velocity(Vec3::new(4.0, 0.0, 0.0))
            .with_ccd(true)
            .to_rapier_body();
        let snap = BodySnapshot::from_rapier(&rb);
        assert!(snap.is_dynamic());
        assert_eq!(snap.translation, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(snap.linear_velocity, Vec3::new(4.0, 0.0, 0.0));
        assert!(snap.ccd);

        let co = ColliderDescriptor::cuboid(1.0, 2.0, 3.0)
            .with_friction(0.75)
            .to_rapier_collider()
            .expect("cuboid builds");
        let co_snap = ColliderSnapshot::from_rapier(&co);
        assert!((co_snap.friction - 0.75).abs() < 1e-6);

        let joint = JointDescriptor::revolute(Vec3::Y)
            .with_anchors(Vec3::X, Vec3::NEG_X)
            .with_contacts_enabled(false)
            .to_rapier_joint(None);
        assert!(!joint.contacts_enabled());
    }
}
