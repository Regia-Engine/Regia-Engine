// SPDX-License-Identifier: MPL-2.0
//! The `phys_v2` backend (ADR-14796): the facade's step runs on the `regia_phys_core` world.
//!
//! The rapier sets stay as the facade's handle and description store: bodies, colliders and
//! joints are still inserted, edited and removed there by every facade system, and queries keep
//! running on rapier's broad-phase tree. The rapier pipeline never steps. Each step:
//!
//! 1. mirrors every rapier body into a core body (rebuilt when its type, colliders, damping or
//!    shape set changes), with the collider shapes baked into the body frame and the rapier mass
//!    properties copied in, so `apply_impulse` on the rapier side and the core solver agree;
//! 2. pushes the facade's writes since the last step (teleports, velocity sets, impulses,
//!    kinematic targets, user forces and torques, wake-ups, gravity) into the core body;
//! 3. mirrors every rapier impulse joint into a core six-dof joint (or a distance joint for
//!    coupled linear axes);
//! 4. steps the core world (`solver_iterations` substeps);
//! 5. closes translation-locked anchors the soft point row left apart (awake dynamic bodies
//!    only; velocities are unchanged);
//! 6. closes six-dof rotation limits the soft angular row left past their bounds, rotating
//!    about the anchors (a free rotation axis is left alone);
//! 7. closes the anchors once more, because a hinge correction can separate the next joint;
//! 8. for a body locked on every axis, puts the pose back to the pre-step pose carried by the
//!    locked velocity and writes that velocity back (a partial lock stays a gap);
//! 9. writes the core poses, velocities and sleep states back into the rapier bodies and their
//!    colliders, and refreshes rapier's broad-phase tree so queries see the new poses;
//! 10. turns the core's touching contact pairs, sensor overlaps and joint reactions into the
//!     facade's raw events and joint loads.
//!
//! Every write the core cannot express is a gap with a capability name, counted and reported by
//! [`crate::PhysicsWorld::backend_info`] and warned about once.
//!
//! Positions are `f32` (the `Pos` alias of the core): precision degrades past about 16 km from
//! the origin.

use std::collections::{BTreeMap, BTreeSet};

use rapier3d::dynamics::{
    GenericJoint, ImpulseJointHandle, JointAxesMask, LockedAxes, MotorModel, RigidBody,
    RigidBodyAdditionalMassProps, RigidBodyHandle, RigidBodyType,
};
use rapier3d::geometry::{ColliderHandle, TypedShape};
use rapier3d::math::Pose;
use rapier3d::pipeline::ActiveEvents;
use rapier3d::pipeline::{QueryFilter, QueryFilterFlags};
use regia_core::math::Vec3;
use regia_phys_core::constants::SPECULATIVE_DISTANCE;
use regia_phys_core::det_math::{DetMath, PinnedLibm};
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::hash::StateHash;
use regia_phys_core::joint::{
    DistanceJointDef, JointId as CoreJointId, MotorSettings, MotorState, SixDofAxis, SixDofJointDef,
    SpringMode, SpringSettings, SwingType,
};
use regia_phys_core::linalg::{Mat3, Transform};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::{
    BodyDef, BodyId as CoreBodyId, BodyType, Filter, MassData, Quaternion, Shape, ShapeDef, World, WorldDef,
};

use super::{StepOutcome, StepParams};
use crate::components::ColliderHandle as Cid;
use crate::contact_view::{CorePair, ManifoldView, PairRef, PairView, PointView};
use crate::convert::{from_rapier_pose, from_rapier_vec3};
use crate::events::RawEvent;
use crate::world::PhysicsWorld;

/// Segments around a cylinder or cone when it becomes a core hull.
const ROUND_SUBDIVISIONS: u32 = 16;

/// Radius of the placeholder sphere a body without solid colliders carries (the core needs a
/// shape per body; the placeholder is a sensor with an empty mask, so nothing touches it).
const PLACEHOLDER_RADIUS: f32 = 0.01;

/// Near-contact depth the swept-CCD clamp treats as already owned by the step.
///
/// The core keeps resting contacts inside `SPECULATIVE_DISTANCE` (4 × linear slop). Pairs
/// inside that band stay with the solver unless part of the body swings through the contact
/// plane during the step.
const PREDICTION_DISTANCE: f32 = regia_phys_core::constants::SPECULATIVE_DISTANCE;

/// Capability names the phys_v2 backend reports as unsupported (spec 15 § 8 names where one
/// exists). A facade path that needs one keeps rapier's description but the core step ignores it.
pub(crate) const UNSUPPORTED: &[&str] = &[
    "vehicles",
    "locked-axes",
    "combine-rules",
    "dynamic-mesh",
    "joint-friction",
    "islands",
    "compound-children",
    "soft-bodies",
];

/// One mirrored body.
#[derive(Debug, Clone)]
struct BodyMirror {
    /// The core body.
    id: CoreBodyId,
    /// What the core body was built from; a change rebuilds it.
    signature: Vec<u32>,
    /// The collider of each core child, in child order (child `-1` is the first).
    children: Vec<ColliderHandle>,
    /// The rapier state as last written by this backend: a difference is a facade write.
    written: Written,
    /// What the core mass was copied from (see [`mass_key`]); a change re-copies it.
    mass: Vec<u32>,
}

/// A body's rapier state as this backend last left it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Written {
    pose: [u32; 7],
    linear: [u32; 3],
    angular: [u32; 3],
    sleeping: bool,
}

impl Written {
    fn of(rb: &RigidBody) -> Self {
        let p = rb.position();
        let (t, r) = (p.translation, p.rotation);
        let (l, a) = (rb.linvel(), rb.angvel());
        Self {
            pose: [t.x, t.y, t.z, r.x, r.y, r.z, r.w].map(f32::to_bits),
            linear: [l.x, l.y, l.z].map(f32::to_bits),
            angular: [a.x, a.y, a.z].map(f32::to_bits),
            sleeping: rb.is_sleeping(),
        }
    }
}

/// One mirrored joint.
#[derive(Debug, Clone)]
struct JointMirror {
    id: CoreJointId,
    signature: Vec<u32>,
    /// Length of the structural prefix of `signature` (bodies, masks, frames, limit range).
    /// A change past this index is a motor tune and is written onto the live joint.
    structure_len: usize,
}

/// An ordered collider pair key (raw index and generation of each side).
type PairKey = ((u32, u32), (u32, u32));

/// The phys_v2 backend's state inside [`PhysicsWorld`].
pub(crate) struct V2State {
    /// The core world.
    world: World,
    /// Rapier body (index, generation) → its core mirror.
    bodies: BTreeMap<(u32, u32), BodyMirror>,
    /// Rapier joint (index, generation) → its core mirror.
    joints: BTreeMap<(u32, u32), JointMirror>,
    /// Solid collider pairs touching after the last step.
    touching: BTreeSet<PairKey>,
    /// Sensor overlaps after the last step.
    sensing: BTreeSet<PairKey>,
    /// Joint (force N, torque N·m) after the last step.
    pub(crate) joint_loads: BTreeMap<(u32, u32), (f32, f32)>,
    /// Multibody (articulated) joint → its core mirror, keyed by the joint handle.
    multibody_joints: BTreeMap<(u32, u32), JointMirror>,
    /// Step length (s) of the last step, used to scale motor impulses into N·m.
    step_dt: f32,
    /// Gap capability → times hit.
    pub(crate) gaps: BTreeMap<&'static str, u64>,
}

impl Default for V2State {
    fn default() -> Self {
        Self {
            world: World::new(WorldDef::default()),
            bodies: BTreeMap::new(),
            joints: BTreeMap::new(),
            touching: BTreeSet::new(),
            sensing: BTreeSet::new(),
            joint_loads: BTreeMap::new(),
            multibody_joints: BTreeMap::new(),
            step_dt: 0.0,
            gaps: BTreeMap::new(),
        }
    }
}

impl V2State {
    /// Counts a gap and warns the first time it is hit.
    fn gap(&mut self, capability: &'static str) {
        let count = self.gaps.entry(capability).or_insert(0);
        if *count == 0 {
            tracing::warn!(
                capability,
                "phys_v2: not supported by this backend; the step ignores it"
            );
        }
        *count += 1;
    }

    /// The core world's mode name.
    pub(crate) fn mode_name(&self) -> &'static str {
        match self.world.def().mode {
            regia_phys_core::Mode::Strict => "Strict",
            regia_phys_core::Mode::Fast => "Fast",
        }
    }

    /// The core world's state hash.
    pub(crate) fn state_hash(&self) -> u64 {
        self.world.state_hash()
    }

    /// Drive torque (N·m) of the joint `key` after the last step, or `0` when it has no motor load.
    ///
    /// The value is the three angular motor rows only. [`World::joint_reaction`] also includes
    /// limit and lock rows, which are not a drive.
    pub(crate) fn drive_torque(&self, key: (u32, u32)) -> f32 {
        let Some(mirror) = self.joints.get(&key) else {
            return 0.0;
        };
        if !(self.step_dt.is_finite() && self.step_dt > 0.0) {
            return 0.0;
        }
        self.world
            .joint_motor_torque(mirror.id, self.step_dt)
            .unwrap_or(0.0)
    }

    /// Saves the core world and the pair sets the next step diffs against.
    pub(crate) fn save(&self) -> Result<V2Snapshot, String> {
        let core = self.world.save_snapshot().map_err(|e| format!("{e:?}"))?;
        Ok(V2Snapshot {
            core,
            touching: self.touching.clone(),
            sensing: self.sensing.clone(),
        })
    }
}

/// A saved phys_v2 state: the core world bytes and the event pair sets.
#[derive(Debug, Clone)]
pub(crate) struct V2Snapshot {
    core: Vec<u8>,
    touching: BTreeSet<PairKey>,
    sensing: BTreeSet<PairKey>,
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

fn cv(v: rapier3d::math::Vector) -> regia_phys_core::Vec3 {
    regia_phys_core::Vec3::new(v.x, v.y, v.z)
}

fn rv(v: regia_phys_core::Vec3) -> rapier3d::math::Vector {
    rapier3d::math::Vector::new(v.x, v.y, v.z)
}

fn cq(r: rapier3d::math::Rotation) -> Quaternion {
    Quaternion::new(regia_phys_core::Vec3::new(r.x, r.y, r.z), r.w)
}

fn rq(q: Quaternion) -> rapier3d::math::Rotation {
    rapier3d::math::Rotation::from(rapier3d::math::glamx::Quat::from_xyzw(q.v.x, q.v.y, q.v.z, q.s))
}

fn ct(p: &Pose) -> Transform {
    Transform::new(cv(p.translation), cq(p.rotation))
}

fn key(handle: RigidBodyHandle) -> (u32, u32) {
    handle.into_raw_parts()
}

fn ckey(handle: ColliderHandle) -> (u32, u32) {
    handle.into_raw_parts()
}

fn pair(a: ColliderHandle, b: ColliderHandle) -> PairKey {
    let (ka, kb) = (ckey(a), ckey(b));
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

fn collider_from_key(k: (u32, u32)) -> ColliderHandle {
    ColliderHandle::from_raw_parts(k.0, k.1)
}

// ---------------------------------------------------------------------------
// Shapes
// ---------------------------------------------------------------------------

/// One collider's geometry in the body frame, as core shapes (a parry compound gives several).
fn collider_geometry(shape: &dyn rapier3d::parry::shape::Shape, pose: &Pose, out: &mut Vec<Shape>) -> bool {
    let hull = |(points, tris): (Vec<rapier3d::math::Vector>, Vec<[u32; 3]>)| -> Option<Shape> {
        let points: Vec<_> = points.into_iter().map(|p| cv(pose.transform_point(p))).collect();
        Hull::from_triangles(&points, &tris).ok().map(Shape::Hull)
    };
    let mesh = |(points, tris): (Vec<rapier3d::math::Vector>, Vec<[u32; 3]>)| -> Option<Shape> {
        let vertices: Vec<_> = points.into_iter().map(|p| cv(pose.transform_point(p))).collect();
        let indices: Vec<u32> = tris.iter().flatten().copied().collect();
        Mesh::build(&MeshDef::new(&vertices, &indices)).map(Shape::mesh)
    };
    let built = match shape.as_typed_shape() {
        TypedShape::Ball(ball) => Some(Shape::sphere(cv(pose.translation), ball.radius)),
        TypedShape::Capsule(capsule) => Some(Shape::capsule(
            cv(pose.transform_point(capsule.segment.a)),
            cv(pose.transform_point(capsule.segment.b)),
            capsule.radius,
        )),
        TypedShape::Cuboid(cuboid) => hull(cuboid.to_trimesh()),
        TypedShape::RoundCuboid(round) => hull(round.inner_shape.to_trimesh()),
        TypedShape::ConvexPolyhedron(poly) => hull(poly.to_trimesh()),
        TypedShape::RoundConvexPolyhedron(round) => hull(round.inner_shape.to_trimesh()),
        TypedShape::Cylinder(cylinder) => hull(cylinder.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::RoundCylinder(round) => hull(round.inner_shape.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::Cone(cone) => hull(cone.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::RoundCone(round) => hull(round.inner_shape.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::TriMesh(trimesh) => mesh((trimesh.vertices().to_vec(), trimesh.indices().to_vec())),
        TypedShape::HeightField(field) => mesh(field.to_trimesh()),
        TypedShape::HalfSpace(half) => {
            let normal = pose.rotation * half.normal;
            Some(Shape::half_space(cv(normal), normal.dot(pose.translation)))
        }
        TypedShape::Compound(compound) => {
            let mut all = true;
            for (child_pose, child) in compound.shapes() {
                all &= collider_geometry(child.as_ref(), &(*pose * *child_pose), out);
            }
            return all;
        }
        _ => None,
    };
    match built {
        Some(shape) => {
            out.push(shape);
            true
        }
        None => false,
    }
}

/// The core body definition of a rapier body: its shape, filter and material from its solid
/// colliders, and the collider of each core child.
fn body_def(
    physics: &PhysicsWorld,
    rb: &RigidBody,
    gaps: &mut Vec<&'static str>,
) -> (BodyDef, Vec<ColliderHandle>) {
    let body_type = match rb.body_type() {
        RigidBodyType::Dynamic => BodyType::Dynamic,
        RigidBodyType::Fixed => BodyType::Static,
        RigidBodyType::KinematicPositionBased | RigidBodyType::KinematicVelocityBased => BodyType::Kinematic,
        // A soft-body cluster proxy's pose comes from rapier's particles, which never step here:
        // it is mirrored as a kinematic body and the gap is counted.
        RigidBodyType::SoftFrame => {
            gaps.push("soft-bodies");
            BodyType::Kinematic
        }
    };
    let mut shapes: Vec<Shape> = Vec::new();
    let mut children: Vec<ColliderHandle> = Vec::new();
    let mut first_solid = None;
    for &handle in rb.colliders() {
        let Some(co) = physics.colliders.get(handle) else {
            continue;
        };
        if co.is_sensor() || !co.is_enabled() {
            continue;
        }
        let local = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
        let before = shapes.len();
        if !collider_geometry(co.shape(), &local, &mut shapes) {
            gaps.push("dynamic-mesh");
        }
        for _ in before..shapes.len() {
            children.push(handle);
        }
        if first_solid.is_none() && shapes.len() > before {
            first_solid = Some(handle);
        }
    }
    if body_type == BodyType::Dynamic && shapes.iter().any(|s| matches!(s, Shape::Mesh(_))) {
        // A core mesh is static-only: a moving mesh collides by its other children only.
        gaps.push("dynamic-mesh");
        let mut kept_shapes = Vec::new();
        let mut kept_children = Vec::new();
        for (shape, child) in shapes.into_iter().zip(children) {
            if !matches!(shape, Shape::Mesh(_)) {
                kept_shapes.push(shape);
                kept_children.push(child);
            }
        }
        shapes = kept_shapes;
        children = kept_children;
    }
    let geometry = match shapes.len() {
        0 => None,
        1 => shapes.pop(),
        _ => {
            let parts: Vec<CompoundChild> = shapes
                .iter()
                .cloned()
                .map(|s| CompoundChild::new(s, Transform::IDENTITY))
                .collect();
            match Compound::new(parts) {
                Ok(compound) => Some(Shape::compound(compound)),
                Err(_) => {
                    // Half-spaces, height fields and meshes cannot be compound children: keep the
                    // first child alone.
                    gaps.push("compound-children");
                    children.truncate(1);
                    shapes.into_iter().next()
                }
            }
        }
    };
    let solid = geometry.is_some();
    let mut shape_def = ShapeDef::new(
        geometry.unwrap_or_else(|| Shape::sphere(regia_phys_core::Vec3::ZERO, PLACEHOLDER_RADIUS)),
    );
    // The core only calls the custom-filter and pre-solve callbacks when the corresponding
    // per-shape switch is set; both are on whenever the facade has a hook installed, so the
    // hook sees every pair. Without a hook the switch costs a branch and the callback is a no-op.
    shape_def.enable_custom_filtering = physics.contact_filter.is_some();
    shape_def.enable_pre_solve_events = physics.contact_pre_solve.is_some();
    if solid {
        if let Some(co) = first_solid.and_then(|h| physics.colliders.get(h)) {
            let groups = co.collision_groups();
            shape_def.filter = Filter {
                category_bits: u64::from(groups.memberships.bits()),
                mask_bits: u64::from(groups.filter.bits()),
                group_index: 0,
            };
            shape_def.material.friction = co.friction();
            shape_def.material.restitution = co.restitution();
        }
        // The core samples a contact's pre-solve normal velocity only for shapes with hit events,
        // and that sample is the closing speed a `CollisionStarted` carries.
        shape_def.enable_hit_events = children
            .iter()
            .any(|&h| has(physics, h, ActiveEvents::COLLISION_EVENTS));
    } else {
        children.clear();
        shape_def.is_sensor = true;
        shape_def.filter = Filter {
            category_bits: 0,
            mask_bits: 0,
            group_index: 0,
        };
    }
    let pose = rb.position();
    let mut def = BodyDef::new(body_type, cv(pose.translation), shape_def);
    def.rotation = cq(pose.rotation);
    def.linear_velocity = cv(rb.linvel());
    def.angular_velocity = cv(rb.angvel());
    def.linear_damping = rb.linear_damping();
    def.angular_damping = rb.angular_damping();
    def.gravity_scale = rb.gravity_scale();
    def.is_bullet = rb.is_ccd_enabled();
    if def.is_bullet && body_type == BodyType::Dynamic {
        def.safety_factor = ccd_safety_factor(&def.shape.geometry, def.safety_factor);
    }
    def.enable_sleep = can_sleep(rb);
    // A lock on every axis is corrected after the step. A lock on only some axes is not.
    if rb.locked_axes().bits() != 0 && rb.locked_axes() != LockedAxes::all() {
        gaps.push("locked-axes");
    }
    (def, children)
}

/// Continuous-collision safety factor of a CCD (`RigidBody::ccd`) body: it is swept as soon as its
/// step motion passes the core's speculative contact margin.
///
/// The core's default factor sweeps a body only once it moves half its thinnest extent in a step.
/// Below that only speculative contacts stop it, and they reach [`SPECULATIVE_DISTANCE`], so a
/// 0.25 m sphere moving 0.1 m a step can sink up to 0.08 m into the floor it lands on before the
/// solver pushes it out. With `SPECULATIVE_DISTANCE / min_extent` every motion the speculative
/// contacts cannot cover is swept. The factor never rises above the core's `default`, so shapes
/// thinner than twice the margin keep it.
fn ccd_safety_factor(shape: &Shape, default: f32) -> f32 {
    let (min_extent, _) = shape.extent(regia_phys_core::Vec3::ZERO);
    if min_extent.is_finite() && min_extent > 0.0 {
        (SPECULATIVE_DISTANCE / min_extent).min(default)
    } else {
        default
    }
}

/// Writes a body's rebuild signature into `sig` (cleared first, so the caller reuses the buffer
/// across bodies). Returns whether the body still exists. What a core body is rebuilt on: type,
/// enabled flag, damping, CCD, and each collider's handle, shape-change counter and offset bits.
fn body_signature_into(physics: &PhysicsWorld, handle: RigidBodyHandle, sig: &mut Vec<u32>) -> bool {
    sig.clear();
    let Some(rb) = physics.bodies.get(handle) else {
        return false;
    };
    sig.extend_from_slice(&[
        rb.body_type() as u32,
        u32::from(rb.is_enabled()),
        rb.linear_damping().to_bits(),
        rb.angular_damping().to_bits(),
        u32::from(rb.is_ccd_enabled()),
        u32::from(can_sleep(rb)),
        u32::from(physics.contact_filter.is_some()),
        u32::from(physics.contact_pre_solve.is_some()),
    ]);
    for &handle in rb.colliders() {
        let (index, generation) = ckey(handle);
        sig.extend_from_slice(&[index, generation]);
        if let Some(co) = physics.colliders.get(handle) {
            sig.push(
                u32::from(co.is_sensor())
                    | (u32::from(co.is_enabled()) << 1)
                    | (u32::from(co.active_events().contains(ActiveEvents::COLLISION_EVENTS)) << 2),
            );
            let groups = co.collision_groups();
            sig.extend_from_slice(&[groups.memberships.bits(), groups.filter.bits()]);
            sig.extend_from_slice(&[co.friction().to_bits(), co.restitution().to_bits()]);
            // The shape's local bounds stand in for its geometry: a resized shape changes them.
            let local = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
            let aabb = co.shape().compute_aabb(&local);
            for v in [aabb.mins, aabb.maxs] {
                sig.extend_from_slice(&[v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]);
            }
        }
    }
    true
}

/// Whether rapier lets the body sleep: `RigidBodyBuilder::can_sleep(false)` and the facade's
/// `can_sleep = false` both write a negative linear threshold.
fn can_sleep(rb: &RigidBody) -> bool {
    rb.activation().normalized_linear_threshold >= 0.0
}

/// Writes a body's mass-input key into `key` (cleared first, so the caller reuses the buffer
/// across bodies). Returns whether the body still exists. The key is the inputs of a body's mass:
/// its additional (explicit) mass properties and each collider's density. Rapier recomputes the
/// mass from these in its pipeline, which never runs here, so a change is what tells this backend
/// to recompute and re-copy it.
fn mass_key_into(physics: &PhysicsWorld, handle: RigidBodyHandle, key: &mut Vec<u32>) -> bool {
    key.clear();
    let Some(rb) = physics.bodies.get(handle) else {
        return false;
    };
    match rb.mass_properties().additional_local_mprops.as_deref() {
        None => key.push(0),
        Some(RigidBodyAdditionalMassProps::Mass(mass)) => key.extend_from_slice(&[1, mass.to_bits()]),
        Some(RigidBodyAdditionalMassProps::MassProps(props)) => {
            let (c, i, f) = (
                props.local_com,
                props.inv_principal_inertia,
                props.principal_inertia_local_frame,
            );
            key.extend_from_slice(&[2, props.inv_mass.to_bits()]);
            key.extend_from_slice(&[c.x, c.y, c.z, i.x, i.y, i.z, f.x, f.y, f.z, f.w].map(f32::to_bits));
        }
    }
    for &handle in rb.colliders() {
        key.push(
            physics
                .colliders
                .get(handle)
                .map_or(0, |co| co.density().to_bits()),
        );
    }
    true
}

/// Copies rapier's mass properties (colliders plus any explicit `Mass`) into the core body.
fn copy_mass(world: &mut World, id: CoreBodyId, rb: &RigidBody) {
    if !rb.is_dynamic() {
        return;
    }
    let props = rb.mass_properties().local_mprops;
    let mass = props.mass();
    if !(mass.is_finite() && mass > 0.0) {
        return;
    }
    let inertia = props.reconstruct_inertia_matrix();
    let column = |c: rapier3d::math::Vector| cv(c);
    world.set_mass_data(
        id,
        MassData {
            mass,
            center: cv(props.local_com),
            inertia: Mat3 {
                cx: column(inertia.x_axis),
                cy: column(inertia.y_axis),
                cz: column(inertia.z_axis),
            },
        },
    );
}

// ---------------------------------------------------------------------------
// Joints
// ---------------------------------------------------------------------------

const AXES: [SixDofAxis; 6] = [
    SixDofAxis::TranslationX,
    SixDofAxis::TranslationY,
    SixDofAxis::TranslationZ,
    SixDofAxis::RotationX,
    SixDofAxis::RotationY,
    SixDofAxis::RotationZ,
];

/// Structural prefix, then the motor tune. The prefix length is the split: a tune-only change
/// keeps the core joint and its warm start (see ADR-15067).
fn joint_signature(data: &GenericJoint, a: CoreBodyId, b: CoreBodyId) -> (Vec<u32>, usize) {
    let mut sig = vec![
        a.index() as u32,
        b.index() as u32,
        u32::from(data.locked_axes.bits()),
        u32::from(data.limit_axes.bits()),
        u32::from(data.motor_axes.bits()),
        u32::from(data.coupled_axes.bits()),
        u32::from(data.contacts_enabled),
        u32::from(data.is_enabled()),
    ];
    for frame in [&data.local_frame1, &data.local_frame2] {
        let (t, r) = (frame.translation, frame.rotation);
        sig.extend([t.x, t.y, t.z, r.x, r.y, r.z, r.w].map(f32::to_bits));
    }
    for limit in &data.limits {
        sig.extend([limit.min, limit.max].map(f32::to_bits));
    }
    let structure_len = sig.len();
    for motor in &data.motors {
        sig.extend(
            [
                motor.target_vel,
                motor.target_pos,
                motor.stiffness,
                motor.damping,
                motor.max_force,
            ]
            .map(f32::to_bits),
        );
        sig.push(u32::from(matches!(motor.model, MotorModel::ForceBased)));
    }
    (sig, structure_len)
}

/// Builds the core joint of a rapier joint between core bodies `a` and `b`.
fn create_joint(world: &mut World, data: &GenericJoint, a: CoreBodyId, b: CoreBodyId) -> Option<CoreJointId> {
    let mut base = regia_phys_core::joint::JointDef {
        local_frame_a: ct(&data.local_frame1),
        local_frame_b: ct(&data.local_frame2),
        collide_connected: data.contacts_enabled,
        ..Default::default()
    };
    base.user_data = 0;
    if data.coupled_axes.contains(JointAxesMask::LIN_AXES) {
        let limit = data.limits[0];
        let def = DistanceJointDef {
            base,
            length: limit.max,
            enable_spring: true,
            hertz: 0.0,
            enable_limit: true,
            min_length: limit.min,
            max_length: limit.max,
            ..Default::default()
        };
        return world.create_distance_joint(a, b, &def).ok();
    }
    let mut def = SixDofJointDef {
        base,
        swing_type: SwingType::Pyramid,
        ..Default::default()
    };
    let locked = data.locked_axes.bits();
    let limited = data.limit_axes.bits();
    for (i, axis) in AXES.into_iter().enumerate() {
        let bit = 1u8 << i;
        if locked & bit != 0 {
            def.make_fixed_axis(axis);
        } else if limited & bit != 0 {
            def.set_limited_axis(axis, data.limits[i].min, data.limits[i].max);
        } else {
            def.make_free_axis(axis);
        }
    }
    apply_motors(data, &mut def);
    world.create_six_dof_joint(a, b, &def).ok()
}

/// Copies rapier motor rows onto `def`. Undriven axes stay at the def's defaults, so an in-place
/// update matches a joint `create_joint` would build.
fn apply_motors(data: &GenericJoint, def: &mut SixDofJointDef) {
    let locked = data.locked_axes.bits();
    let motors = data.motor_axes.bits();
    let mut target_angles = [0.0f32; 3];
    for (i, motor) in data.motors.iter().enumerate() {
        let bit = 1u8 << i;
        if motors & bit == 0 || locked & bit != 0 {
            continue;
        }
        let mode = match motor.model {
            MotorModel::AccelerationBased => SpringMode::MassNormalizedStiffnessAndDamping,
            MotorModel::ForceBased => SpringMode::StiffnessAndDamping,
        };
        let limit = if motor.max_force.is_finite() {
            motor.max_force
        } else {
            f32::MAX
        };
        def.motor_settings[i] = MotorSettings {
            spring: SpringSettings {
                mode,
                frequency_or_stiffness: motor.stiffness,
                damping: motor.damping,
            },
            min_force_limit: -limit,
            max_force_limit: limit,
            min_torque_limit: -limit,
            max_torque_limit: limit,
        };
        let positional = motor.stiffness > 0.0;
        def.motor_state[i] = if positional {
            MotorState::Position
        } else {
            MotorState::Velocity
        };
        if i < 3 {
            if positional {
                set_component(&mut def.target_position, i, motor.target_pos);
            } else {
                set_component(&mut def.target_velocity, i, motor.target_vel);
            }
        } else if positional {
            target_angles[i - 3] = motor.target_pos;
        } else {
            set_component(&mut def.target_angular_velocity, i - 3, motor.target_vel);
        }
    }
    if target_angles.iter().any(|a| *a != 0.0) {
        def.target_orientation = orientation_from_angles(target_angles);
    }
}

/// Writes the rapier motor tune onto an existing six-dof joint. A distance joint returns
/// [`regia_phys_core::joint::JointError::InvalidJoint`] and the caller rebuilds it.
fn write_motor_tune(
    world: &mut World,
    id: CoreJointId,
    joint: &rapier3d::dynamics::ImpulseJoint,
) -> Result<(), regia_phys_core::joint::JointError> {
    let mut def = SixDofJointDef::default();
    apply_motors(&joint.data, &mut def);
    world.update_six_dof_motors(id, &def)
}

fn set_component(v: &mut regia_phys_core::Vec3, i: usize, value: f32) {
    match i {
        0 => v.x = value,
        1 => v.y = value,
        _ => v.z = value,
    }
}

/// The rotation X·Y·Z by per-axis angles, with the core's pinned sine and cosine (the bits feed
/// the lockstep state).
fn orientation_from_angles(angles: [f32; 3]) -> Quaternion {
    let math = PinnedLibm;
    let axis_quat = |i: usize, angle: f32| {
        let (s, c) = math.sin_cos(0.5 * angle);
        let mut v = regia_phys_core::Vec3::ZERO;
        set_component(&mut v, i, s);
        Quaternion::new(v, c)
    };
    let mul = |a: Quaternion, b: Quaternion| {
        Quaternion::new(
            a.v.cross(b.v) + b.v.scale(a.s) + a.v.scale(b.s),
            a.s * b.s - a.v.dot(b.v),
        )
    };
    mul(
        mul(axis_quat(0, angles[0]), axis_quat(1, angles[1])),
        axis_quat(2, angles[2]),
    )
}

// ---------------------------------------------------------------------------
// The step
// ---------------------------------------------------------------------------

/// Advances `physics` one step on the core world (see the module docs).
pub(crate) fn step_world(physics: &mut PhysicsWorld, gravity: Vec3, params: StepParams) -> StepOutcome {
    let _span = tracing::trace_span!("phys_v2.step").entered();
    let started = std::time::Instant::now();
    let mut state = std::mem::take(&mut physics.backend.v2);

    if gravity.is_finite() {
        state
            .world
            .set_gravity(regia_phys_core::Vec3::new(gravity.x, gravity.y, gravity.z));
    }
    let substeps = params.solver_iterations.max(1);
    state.world.set_substeps(substeps);
    state.step_dt = params.dt;

    sync_bodies(physics, &mut state, params.dt);
    sync_joints(physics, &mut state);
    sync_multibody_joints(physics, &mut state);
    // The facade's contact filter and pre-solve hooks run inside the core step (body order, no
    // allocation per contact). Installed fresh each step so the core-id → handle map stays current.
    install_hooks(physics, &mut state);
    // Snapshot after the facade's velocity writes, so a lock sees the velocity it was given.
    let locks = capture_full_locks(physics, &state);

    state.world.step(params.dt);
    // After the step, before a full-body lock overwrites the pose. See ADR-15067.
    // Anchors and rotation limits alternate. The last pass is anchors, so a hinge correction
    // cannot leave the next anchor open, and the lock restore still sees the closed pose.
    for _ in 0..8 {
        state.world.project_locked_anchors(1);
        state.world.project_rotation_limits(1);
    }
    state.world.project_locked_anchors(1);
    restore_full_locks(&mut state.world, &locks, params.dt, substeps);

    write_back(physics, &mut state);
    refresh_colliders(physics);
    emit_events(physics, &mut state, params.dt);

    physics.backend.v2 = state;
    StepOutcome {
        elapsed_secs: started.elapsed().as_secs_f64(),
        prediction_distance: PREDICTION_DISTANCE,
    }
}

/// Mirrors the rapier bodies into core bodies and pushes the facade's writes.
fn sync_bodies(physics: &mut PhysicsWorld, state: &mut V2State, dt: f32) {
    // Bodies gone from rapier leave the core first. The core does not destroy a body's joints,
    // and a joint destroyed after its body would unlink from an island the body removal already
    // tore down, so the joint mirrors go before any body.
    // Removed bodies are found with an O(1) generation-checked set lookup instead of building a
    // live key set first; `contains` checks the generation, so a re-used index is not a hit.
    let gone: Vec<(u32, u32)> = state
        .bodies
        .keys()
        .filter(|&k| !physics.bodies.contains(RigidBodyHandle::from_raw_parts(k.0, k.1)))
        .copied()
        .collect();
    if !gone.is_empty() {
        drop_joints(state);
    }
    for k in gone {
        if let Some(mirror) = state.bodies.remove(&k) {
            state.world.destroy_body(mirror.id);
        }
    }
    let handles: Vec<RigidBodyHandle> = physics.bodies.iter().map(|(h, _)| h).collect();
    let mut gaps = Vec::new();
    // A body's signature and mass key are compared against the mirror's stored values each step;
    // these scratch buffers are reused across bodies, so the per-step comparison allocates nothing
    // (a rebuild or a mass change copies the buffer into the mirror, which is rare).
    let mut signature = Vec::new();
    let mut mass = Vec::new();
    for handle in handles {
        let k = key(handle);
        if !body_signature_into(physics, handle, &mut signature) {
            continue;
        }
        let rebuild = state.bodies.get(&k).is_none_or(|m| m.signature != signature);
        if rebuild {
            if let Some(old) = state.bodies.remove(&k) {
                // Joints go before their body (see above); the joint pass rebuilds them against
                // the new core body.
                drop_joints(state);
                state.world.destroy_body(old.id);
            }
            if let Some(rb) = physics.bodies.get_mut(handle) {
                rb.recompute_mass_properties_from_colliders(&physics.colliders);
            }
            let Some(rb) = physics.bodies.get(handle) else {
                continue;
            };
            if !rb.is_enabled() {
                continue;
            }
            let (mut def, children) = body_def(physics, rb, &mut gaps);
            // A start-asleep body (`RigidBody::start_asleep`) is woken in rapier for its first
            // step and put back to sleep after it; the facade never pushes a sleep into the core,
            // so the core body is created asleep with the core's own start-asleep rule (asleep at
            // its placed pose until something touches it). Otherwise the core runs it awake and
            // the next write-back wakes it in rapier, a wake message nothing caused.
            def.start_asleep = def.body_type == BodyType::Dynamic
                && def.enable_sleep
                && physics.start_asleep_running.contains(&handle);
            let Ok(id) = state.world.create_body(&def) else {
                gaps.push("body-def");
                continue;
            };
            // Any other body created asleep in rapier starts awake in the core; the write-back
            // after the step reports the core's sleep state.
            copy_mass(&mut state.world, id, rb);
            mass_key_into(physics, handle, &mut mass);
            let mirror = state.bodies.entry(k).or_insert(BodyMirror {
                id,
                signature: signature.clone(),
                children,
                written: Written::of(rb),
                mass: mass.clone(),
            });
            // The per-step writes a definition does not carry (a kinematic body's next pose,
            // user forces) apply to a rebuilt body too: a fixed body turned kinematic this step
            // already has its first target, which the write-back would otherwise overwrite.
            push_writes(&mut state.world, mirror, rb, dt);
            continue;
        }
        let Some(mirror) = state.bodies.get_mut(&k) else {
            continue;
        };
        if !mass_key_into(physics, handle, &mut mass) {
            continue;
        }
        if mirror.mass != mass {
            let PhysicsWorld {
                bodies, colliders, ..
            } = &mut *physics;
            if let Some(rb) = bodies.get_mut(handle) {
                rb.recompute_mass_properties_from_colliders(colliders);
                copy_mass(&mut state.world, mirror.id, rb);
            }
            std::mem::swap(&mut mirror.mass, &mut mass);
        }
        let Some(rb) = physics.bodies.get(handle) else {
            continue;
        };
        push_writes(&mut state.world, mirror, rb, dt);
    }
    for g in gaps {
        state.gap(g);
    }
}

/// Destroys every core joint and forgets the joint mirrors, ahead of a core body removal.
fn drop_joints(state: &mut V2State) {
    // Dropping every mirror makes the joint pass re-create the survivors against the current
    // bodies (body removals and rebuilds are rare: a despawn, a collider or a type change).
    let ids: Vec<CoreJointId> = state.joints.values().map(|j| j.id).collect();
    for id in ids {
        let _ = state.world.destroy_joint(id);
    }
    state.joints.clear();
    let ids: Vec<CoreJointId> = state.multibody_joints.values().map(|j| j.id).collect();
    for id in ids {
        let _ = state.world.destroy_joint(id);
    }
    state.multibody_joints.clear();
}

/// Pushes the facade's rapier writes since the last step into the core body.
fn push_writes(world: &mut World, mirror: &mut BodyMirror, rb: &RigidBody, dt: f32) {
    let id = mirror.id;
    let now = Written::of(rb);
    let was = mirror.written;
    if now.sleeping != was.sleeping && !now.sleeping {
        world.wake_body(id);
    }
    if now.pose != was.pose {
        world.set_body_transform(id, ct(rb.position()), true);
    }
    if now.linear != was.linear {
        world.set_linear_velocity(id, cv(rb.linvel()));
    }
    if now.angular != was.angular {
        world.set_angular_velocity(id, cv(rb.angvel()));
    }
    if rb.body_type() == RigidBodyType::KinematicPositionBased {
        // A position-based kinematic body moves exactly to its next pose each step, at the
        // velocity that pose delta implies, and stands still (zero velocity) when it has no new
        // pose; a teleport moves the current pose with the next one and so implies no velocity.
        // The core keeps a kinematic body's last velocity until told otherwise, so both cases
        // are written every step. A velocity-based kinematic body is driven by the velocity
        // written above and keeps it across steps.
        let next = rb.next_position();
        let current = rb.position();
        if next.translation != current.translation || next.rotation != current.rotation {
            // Woken first: the core leaves a sleeping body asleep when the implied velocity is
            // under its sleep threshold, which would stall a slow platform.
            world.wake_body(id);
            world.set_target_transform(id, ct(next), dt, true);
        } else {
            world.set_linear_velocity(id, regia_phys_core::Vec3::ZERO);
            world.set_angular_velocity(id, regia_phys_core::Vec3::ZERO);
        }
    }
    world.set_gravity_scale(id, rb.gravity_scale());
    world.set_dominance(id, rb.dominance_group());
    if rb.is_dynamic() {
        let force = rb.user_force();
        let torque = rb.user_torque();
        let com = world.center_of_mass(id);
        if force != rapier3d::math::Vector::ZERO {
            world.apply_force(id, cv(force), com, true);
        }
        if torque != rapier3d::math::Vector::ZERO {
            apply_torque(world, id, cv(torque), com);
        }
    }
}

/// Applies `torque` as two opposite forces about `com`: `F` at `com + r` and `−F` at `com − r`
/// with `r ⊥ τ` and `F = |τ| / (2|r|) · (τ̂ × r̂)`, so the net force is zero and the moment is `τ`.
fn apply_torque(
    world: &mut World,
    id: CoreBodyId,
    torque: regia_phys_core::Vec3,
    com: regia_phys_core::Vec3,
) {
    let length = torque.dot(torque).sqrt();
    if !(length.is_finite() && length > 0.0) {
        return;
    }
    let axis = torque.scale(1.0 / length);
    // Any unit vector perpendicular to the axis.
    let helper = if axis.x.abs() < 0.9 {
        regia_phys_core::Vec3::new(1.0, 0.0, 0.0)
    } else {
        regia_phys_core::Vec3::new(0.0, 1.0, 0.0)
    };
    let u = axis.cross(helper);
    let u = u.scale(1.0 / u.dot(u).sqrt());
    let r = u.scale(0.5);
    // Moment of F at +r and −F at −r: 2 · (r × F) = 2 · 0.5 · |F| · (u × (τ̂ × u)) = |F| · τ̂.
    let force = axis.cross(u).scale(length);
    world.apply_force(id, force, com + r, true);
    world.apply_force(id, force.scale(-1.0), com - r, true);
}

/// Mirrors the rapier impulse joints into core joints.
fn sync_joints(physics: &PhysicsWorld, state: &mut V2State) {
    let mut live = BTreeSet::new();
    let mut gaps = Vec::new();
    for (handle, joint) in physics.impulse_joints.iter() {
        let k = handle.into_raw_parts();
        let (Some(a), Some(b)) = (
            state.bodies.get(&key(joint.body1())).map(|m| m.id),
            state.bodies.get(&key(joint.body2())).map(|m| m.id),
        ) else {
            continue;
        };
        if !joint.data.is_enabled() {
            continue;
        }
        live.insert(k);
        let (signature, structure_len) = joint_signature(&joint.data, a, b);
        if state.joints.get(&k).is_some_and(|m| m.signature == signature) {
            continue;
        }
        let same_structure = state.joints.get(&k).is_some_and(|m| {
            m.structure_len == structure_len
                && m.signature.len() >= structure_len
                && signature.len() >= structure_len
                && m.signature[..structure_len] == signature[..structure_len]
        });
        if same_structure
            && let Some(id) = state.joints.get(&k).map(|m| m.id)
            && write_motor_tune(&mut state.world, id, joint).is_ok()
        {
            if let Some(mirror) = state.joints.get_mut(&k) {
                mirror.signature = signature;
                mirror.structure_len = structure_len;
            }
            if joint.data.motor_axes.bits() & joint.data.locked_axes.bits() != 0 {
                gaps.push("joint-friction");
            }
            continue;
        }
        if let Some(old) = state.joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
        match create_joint(&mut state.world, &joint.data, a, b) {
            Some(id) => {
                state.joints.insert(
                    k,
                    JointMirror {
                        id,
                        signature,
                        structure_len,
                    },
                );
            }
            None => gaps.push("joint-def"),
        }
        if joint.data.motor_axes.bits() & joint.data.locked_axes.bits() != 0 {
            gaps.push("joint-friction");
        }
    }
    let gone: Vec<(u32, u32)> = state
        .joints
        .keys()
        .filter(|k| !live.contains(k))
        .copied()
        .collect();
    for k in gone {
        if let Some(old) = state.joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
    }
    for g in gaps {
        state.gap(g);
    }
}

/// Installs the facade's contact filter and pre-solve hooks into the core world, wrapping each to
/// translate the core body ids back to the facade's rapier body handles. Rebuilt each step so the
/// core-id → handle map stays current as bodies come and go.
fn install_hooks(physics: &PhysicsWorld, state: &mut V2State) {
    if physics.contact_filter.is_none() && physics.contact_pre_solve.is_none() {
        state
            .world
            .set_custom_filter(None::<fn(CoreBodyId, CoreBodyId) -> bool>);
        state.world.set_pre_solve(
            None::<fn(CoreBodyId, CoreBodyId, regia_phys_core::Vec3, regia_phys_core::Vec3) -> bool>,
        );
        return;
    }
    let reverse: BTreeMap<CoreBodyId, RigidBodyHandle> = state
        .bodies
        .iter()
        .map(|(&(index, generation), mirror)| (mirror.id, RigidBodyHandle::from_raw_parts(index, generation)))
        .collect();
    match &physics.contact_filter {
        Some(filter) => {
            let filter = filter.clone();
            let reverse = reverse.clone();
            state
                .world
                .set_custom_filter(Some(move |a: CoreBodyId, b: CoreBodyId| {
                    match (reverse.get(&a), reverse.get(&b)) {
                        (Some(ha), Some(hb)) => filter(*ha, *hb),
                        _ => true,
                    }
                }));
        }
        None => state
            .world
            .set_custom_filter(None::<fn(CoreBodyId, CoreBodyId) -> bool>),
    }
    match &physics.contact_pre_solve {
        Some(pre_solve) => {
            let pre_solve = pre_solve.clone();
            let reverse = reverse.clone();
            state.world.set_pre_solve(Some(
                move |a: CoreBodyId,
                      b: CoreBodyId,
                      point: regia_phys_core::Vec3,
                      normal: regia_phys_core::Vec3| {
                    match (reverse.get(&a), reverse.get(&b)) {
                        (Some(ha), Some(hb)) => pre_solve(*ha, *hb, to_glam(point), to_glam(normal)),
                        _ => true,
                    }
                },
            ));
        }
        None => state.world.set_pre_solve(
            None::<fn(CoreBodyId, CoreBodyId, regia_phys_core::Vec3, regia_phys_core::Vec3) -> bool>,
        ),
    }
}

/// A core vector as the facade's glam [`Vec3`](regia_core::math::Vec3).
fn to_glam(v: regia_phys_core::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

/// Mirrors the rapier multibody (articulated) joints into core joints, the same reduced-coordinate
/// descriptions as the impulse joints (a multibody link's `GenericJoint`), so an articulated chain
/// is really constrained by the core solver instead of left free.
fn sync_multibody_joints(physics: &PhysicsWorld, state: &mut V2State) {
    let mut live = BTreeSet::new();
    let mut gaps = Vec::new();
    for (handle, _link_id, multibody, link) in physics.multibody_joints.iter() {
        let k = handle.into_raw_parts();
        let Some(parent_id) = link.parent_id() else {
            continue;
        };
        let Some(parent) = multibody.link(parent_id) else {
            continue;
        };
        let data = &link.joint().data;
        let (Some(a), Some(b)) = (
            state.bodies.get(&key(parent.rigid_body_handle())).map(|m| m.id),
            state.bodies.get(&key(link.rigid_body_handle())).map(|m| m.id),
        ) else {
            continue;
        };
        if !data.is_enabled() {
            continue;
        }
        live.insert(k);
        let (signature, structure_len) = joint_signature(data, a, b);
        if state
            .multibody_joints
            .get(&k)
            .is_some_and(|m| m.signature == signature)
        {
            continue;
        }
        if let Some(old) = state.multibody_joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
        match create_joint(&mut state.world, data, a, b) {
            Some(id) => {
                state.multibody_joints.insert(
                    k,
                    JointMirror {
                        id,
                        signature,
                        structure_len,
                    },
                );
            }
            None => gaps.push("joint-def"),
        }
        if data.motor_axes.bits() & data.locked_axes.bits() != 0 {
            gaps.push("joint-friction");
        }
    }
    let gone: Vec<(u32, u32)> = state
        .multibody_joints
        .keys()
        .filter(|k| !live.contains(k))
        .copied()
        .collect();
    for k in gone {
        if let Some(old) = state.multibody_joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
    }
    for g in gaps {
        state.gap(g);
    }
}

/// Writes the core state back into the rapier bodies.
fn write_back(physics: &mut PhysicsWorld, state: &mut V2State) {
    for (&(index, generation), mirror) in state.bodies.iter_mut() {
        let handle = RigidBodyHandle::from_raw_parts(index, generation);
        let Some(rb) = physics.bodies.get_mut(handle) else {
            continue;
        };
        let id = mirror.id;
        if rb.is_dynamic() || rb.is_kinematic() {
            let pose = Pose::from_parts(rv(state.world.position(id)), rq(state.world.rotation(id)));
            rb.set_position(pose, false);
            if rb.is_kinematic() {
                rb.set_next_kinematic_position(pose);
            }
            let (linear, angular) = (
                rv(state.world.linear_velocity(id)),
                rv(state.world.angular_velocity(id)),
            );
            if rb.body_type() == RigidBodyType::KinematicPositionBased {
                // Rapier's velocity setters ignore a position-based kinematic body (its own
                // pipeline derives the velocity from the pose delta), so the core's implied
                // velocity is written under the velocity-based type and the type is restored.
                rb.set_body_type(RigidBodyType::KinematicVelocityBased, false);
                rb.set_linvel(linear, false);
                rb.set_angvel(angular, false);
                rb.set_body_type(RigidBodyType::KinematicPositionBased, false);
            } else {
                rb.set_linvel(linear, false);
                rb.set_angvel(angular, false);
            }
            let awake = state.world.is_awake(id);
            if awake && rb.is_sleeping() {
                rb.wake_up(false);
            } else if !awake && !rb.is_sleeping() {
                rb.sleep();
            }
        }
        mirror.written = Written::of(rb);
    }
}

/// Moves every attached collider to its body's new pose and refreshes the broad-phase tree the
/// queries run on.
fn refresh_colliders(physics: &mut PhysicsWorld) {
    let PhysicsWorld {
        bodies,
        colliders,
        broad_phase,
        ..
    } = physics;
    // Without the rapier pipeline nothing clears a collider's change flags, so the modified list
    // stops growing after a collider's first edit. Every collider is passed instead; the tree
    // skips the ones whose flags say nothing changed.
    drop(colliders.take_modified());
    let removed: Vec<ColliderHandle> = colliders.take_removed();
    let attached: Vec<(ColliderHandle, Pose)> = colliders
        .iter()
        .filter_map(|(handle, co)| {
            let parent = bodies.get(co.parent()?)?;
            let local = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
            let world = *parent.position() * local;
            (world != *co.position()).then_some((handle, world))
        })
        .collect();
    for (handle, pose) in attached {
        if let Some(co) = colliders.get_mut(handle) {
            co.set_position(pose);
        }
    }
    drop(colliders.take_modified());
    let modified: Vec<ColliderHandle> = colliders.iter().map(|(handle, _)| handle).collect();
    let params = rapier3d::dynamics::IntegrationParameters::default();
    let mut events = Vec::new();
    broad_phase.update(&params, colliders, bodies, &modified, &removed, &mut events);
}

fn has(physics: &PhysicsWorld, handle: ColliderHandle, flag: ActiveEvents) -> bool {
    physics
        .colliders
        .get(handle)
        .is_some_and(|co| co.active_events().contains(flag))
}

/// A core body's id is its dense slot index, so a `Vec` indexed by `BodyId::index()` maps a core
/// body to its mirror (and children) in O(1) with one allocation — cheaper than the `BTreeMap` it
/// replaces. A destroyed body's slot stays `None`.
fn mirrors_by_id(state: &V2State) -> Vec<Option<&BodyMirror>> {
    let max = state.bodies.values().map(|m| m.id.index()).max().unwrap_or(0);
    let mut by_id = vec![None; max + 1];
    for mirror in state.bodies.values() {
        by_id[mirror.id.index()] = Some(mirror);
    }
    by_id
}

/// Turns the step's touching pairs, sensor overlaps and joint reactions into the facade's
/// events and joint loads.
fn emit_events(physics: &mut PhysicsWorld, state: &mut V2State, dt: f32) {
    // Solid contacts.
    let by_core = mirrors_by_id(state);
    let child = |body: CoreBodyId, index: i32| -> Option<ColliderHandle> {
        by_core
            .get(body.index())
            .copied()
            .flatten()?
            .children
            .get(index.max(0) as usize)
            .copied()
    };
    // Pre-solve closing speed per collider pair: the largest `-normal_velocity` over the points
    // of every core contact between the two colliders (the sign is the same whichever way the
    // contact orders its shapes, since flipping swaps both the normal and the velocity difference).
    let mut closing: BTreeMap<PairKey, f32> = BTreeMap::new();
    let mut cursor = 0;
    while let Some((next, slot)) = state.world.touching_slot(cursor) {
        cursor = next;
        let Some(contact) = state.world.touching_contact(slot) else {
            continue;
        };
        let (Some(a), Some(b)) = (
            child(contact.body_a, contact.child_a),
            child(contact.body_b, contact.child_b),
        ) else {
            continue;
        };
        let mut speed = 0.0f32;
        for manifold in contact.manifolds {
            for point in manifold.points() {
                speed = speed.max(-point.normal_velocity);
            }
        }
        let entry = closing.entry(pair(a, b)).or_insert(0.0);
        *entry = entry.max(speed);
    }
    let mut touching = BTreeSet::new();
    let mut forces: Vec<(ColliderHandle, ColliderHandle, f32)> = Vec::new();
    for contact in state.world.touching_pairs() {
        let (Some(a), Some(b)) = (
            child(contact.body_a, contact.child_a),
            child(contact.body_b, contact.child_b),
        ) else {
            continue;
        };
        if a == b {
            continue;
        }
        touching.insert(pair(a, b));
        let force = if dt > 0.0 {
            contact.normal_impulse / dt
        } else {
            0.0
        };
        forces.push((a, b, force));
    }
    // Sensor overlaps, through the rapier query tree refreshed above.
    let mut sensing = BTreeSet::new();
    {
        let sensors: Vec<ColliderHandle> = physics
            .colliders
            .iter()
            .filter(|(_, co)| co.is_sensor() && co.is_enabled())
            .map(|(h, _)| h)
            .collect();
        for sensor in sensors {
            let Some(co) = physics.colliders.get(sensor) else {
                continue;
            };
            let filter = QueryFilter {
                flags: QueryFilterFlags::EXCLUDE_SENSORS,
                groups: Some(co.collision_groups()),
                ..Default::default()
            };
            let pipeline = physics.query_pipeline(filter);
            let sensor_parent = co.parent();
            let sensor_moves = sensor_parent
                .and_then(|p| physics.bodies.get(p))
                .is_some_and(|rb| !rb.is_fixed());
            for (other, other_co) in pipeline.intersect_shape(*co.position(), co.shape()) {
                if other == sensor || (sensor_parent.is_some() && other_co.parent() == sensor_parent) {
                    continue;
                }
                let other_moves = other_co
                    .parent()
                    .and_then(|p| physics.bodies.get(p))
                    .is_some_and(|rb| rb.is_dynamic());
                if !(sensor_moves || other_moves) {
                    continue;
                }
                sensing.insert(pair(sensor, other));
            }
        }
    }
    let collision = ActiveEvents::COLLISION_EVENTS;
    for (set, old) in [(&touching, &state.touching), (&sensing, &state.sensing)] {
        for &(ka, kb) in old.difference(set) {
            let (a, b) = (collider_from_key(ka), collider_from_key(kb));
            // A removed collider still reports its `Stopped` pairs (the flush resolves it).
            let removed = !physics.colliders.contains(a) || !physics.colliders.contains(b);
            if removed || has(physics, a, collision) || has(physics, b, collision) {
                physics.event_buffer.push(RawEvent::Pair {
                    started: false,
                    a: Cid::from_rapier(a),
                    b: Cid::from_rapier(b),
                    closing_speed: 0.0,
                });
            }
        }
        for &(ka, kb) in set.difference(old) {
            let (a, b) = (collider_from_key(ka), collider_from_key(kb));
            if has(physics, a, collision) || has(physics, b, collision) {
                physics.event_buffer.push(RawEvent::Pair {
                    started: true,
                    a: Cid::from_rapier(a),
                    b: Cid::from_rapier(b),
                    closing_speed: closing.get(&(ka, kb)).copied().unwrap_or(0.0),
                });
            }
        }
    }
    for (a, b, magnitude) in forces {
        let threshold = [a, b]
            .into_iter()
            .filter(|h| has(physics, *h, ActiveEvents::CONTACT_FORCE_EVENTS))
            .filter_map(|h| {
                physics
                    .colliders
                    .get(h)
                    .map(|co| co.contact_force_event_threshold())
            })
            .fold(f32::INFINITY, f32::min);
        if (threshold.is_finite() && magnitude > threshold) || (threshold == 0.0 && magnitude > 0.0) {
            physics.event_buffer.push(RawEvent::Force {
                a: Cid::from_rapier(a),
                b: Cid::from_rapier(b),
                magnitude,
            });
        }
    }
    state.touching = touching;
    state.sensing = sensing;
    // Joint loads for `break_force` / `break_torque`.
    state.joint_loads.clear();
    for (&k, mirror) in &state.joints {
        if let Ok((force, torque)) = state.world.joint_reaction(mirror.id, dt) {
            state.joint_loads.insert(k, (force, torque));
        }
    }
}

/// Restores a saved phys_v2 state and writes it back into the rapier bodies.
pub(crate) fn restore(physics: &mut PhysicsWorld, snapshot: &V2Snapshot) -> Result<(), String> {
    let mut state = std::mem::take(&mut physics.backend.v2);
    let result = state
        .world
        .restore_snapshot(&snapshot.core)
        .map_err(|e| format!("{e:?}"));
    if result.is_ok() {
        state.touching = snapshot.touching.clone();
        state.sensing = snapshot.sensing.clone();
        write_back(physics, &mut state);
        refresh_colliders(physics);
    }
    physics.backend.v2 = state;
    result.map(|_| ())
}

/// The joint-load key of a rapier joint handle.
pub(crate) fn joint_key(handle: ImpulseJointHandle) -> (u32, u32) {
    handle.into_raw_parts()
}

/// A body locked on every axis, snapshotted after the facade's writes and before the step.
struct FullLock {
    id: CoreBodyId,
    position: regia_phys_core::Vec3,
    rotation: Quaternion,
    linear: regia_phys_core::Vec3,
    angular: regia_phys_core::Vec3,
}

/// Bodies whose rapier lock covers every axis, with the pose and velocity the step must keep.
///
/// The core has no lock that preserves velocity, so these bodies are integrated here from the
/// velocity the facade wrote. An empty list allocates nothing.
fn capture_full_locks(physics: &PhysicsWorld, state: &V2State) -> Vec<FullLock> {
    let mut locks = Vec::new();
    for (handle, rb) in physics.bodies.iter() {
        if rb.locked_axes() != LockedAxes::all() {
            continue;
        }
        let Some(mirror) = state.bodies.get(&key(handle)) else {
            continue;
        };
        let id = mirror.id;
        locks.push(FullLock {
            id,
            position: state.world.position(id),
            rotation: state.world.rotation(id),
            linear: state.world.linear_velocity(id),
            angular: state.world.angular_velocity(id),
        });
    }
    locks
}

/// Puts each fully locked body back on `position + velocity * dt`, rotation integrated per
/// substep, and writes the snapshotted velocity back so the next step keeps it.
fn restore_full_locks(world: &mut World, locks: &[FullLock], dt: f32, substeps: usize) {
    if locks.is_empty() {
        return;
    }
    let n = substeps.max(1);
    let step = dt.is_finite() && dt > 0.0;
    let h = if step { dt / n as f32 } else { 0.0 };
    for lock in locks {
        let mut position = lock.position;
        let mut rotation = lock.rotation;
        if step {
            for _ in 0..n {
                position += lock.linear.scale(h);
                rotation = rotation.integrate(lock.angular.scale(h));
            }
        }
        world.set_body_transform(lock.id, Transform::new(position, rotation), false);
        world.set_linear_velocity(lock.id, lock.linear);
        world.set_angular_velocity(lock.id, lock.angular);
    }
}

/// The core world's touching contacts after the last step, borrowed, in contact-array order.
///
/// With `only`, the pairs that involve that collider. Each pair borrows the contact's manifolds,
/// so a per-step reader does not allocate a pair list. [`contact_pairs`] is the owned, sorted list.
pub(crate) fn borrowed_contacts(
    physics: &PhysicsWorld,
    only: Option<ColliderHandle>,
) -> BorrowedContacts<'_> {
    BorrowedContacts {
        physics,
        index: 0,
        only,
    }
}

/// A zero-allocation walk of [`borrowed_contacts`].
pub(crate) struct BorrowedContacts<'a> {
    physics: &'a PhysicsWorld,
    index: usize,
    only: Option<ColliderHandle>,
}

impl<'a> Iterator for BorrowedContacts<'a> {
    type Item = PairRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let physics = self.physics;
        let only = self.only;
        let (index, pair) = next_borrowed(physics, self.index, only)?;
        self.index = index;
        Some(pair)
    }
}

/// The next touching pair at or after `index`, and the index the following call passes.
fn next_borrowed<'a>(
    physics: &'a PhysicsWorld,
    mut index: usize,
    only: Option<ColliderHandle>,
) -> Option<(usize, PairRef<'a>)> {
    loop {
        let (resume, slot) = physics.backend.v2.world.touching_slot(index)?;
        index = resume;
        let Some(pair) = pair_from_slot(physics, slot) else {
            continue;
        };
        if only.is_some_and(|collider| collider != pair.collider1 && collider != pair.collider2) {
            continue;
        }
        return Some((index, pair));
    }
}

/// One contact slot as a collider pair, or `None` when it is not touching or a side has no collider.
fn pair_from_slot<'a>(physics: &'a PhysicsWorld, slot: usize) -> Option<PairRef<'a>> {
    let bodies = &physics.backend.v2.bodies;
    let colliders = &physics.colliders;
    let world: &'a World = &physics.backend.v2.world;
    let contact = world.touching_contact(slot)?;
    let a = child_collider(bodies, contact.body_a, contact.child_a)?;
    let b = child_collider(bodies, contact.body_b, contact.child_b)?;
    if a == b {
        return None;
    }
    let (shape_a_body, sign) = if contact.flipped {
        (contact.body_b, -1.0)
    } else {
        (contact.body_a, 1.0)
    };
    let center_a = world.center_of_mass(shape_a_body);
    let pose1 = from_rapier_pose(colliders.get(a)?.position());
    let pose2 = from_rapier_pose(colliders.get(b)?.position());
    let core = CorePair {
        manifolds: contact.manifolds,
        sign,
        center_a,
        pose1,
        pose2,
    };
    let (total_impulse, total_impulse_vector) = core.totals();
    Some(PairRef::from_core(
        a,
        b,
        total_impulse,
        total_impulse_vector,
        core,
    ))
}

/// The collider of one core child. Child `-1` (not a compound) is the first child.
fn child_collider(
    bodies: &BTreeMap<(u32, u32), BodyMirror>,
    body: CoreBodyId,
    index: i32,
) -> Option<ColliderHandle> {
    let mirror = bodies.values().find(|mirror| mirror.id == body)?;
    mirror.children.get(index.max(0) as usize).copied()
}

/// The core world's touching contacts after the last step as collider pairs, in the core's
/// `(body, child)` order; with `only`, the pairs that involve that collider.
///
/// A core point stores its offsets from both bodies' centers of mass (world orientation) to the
/// mid-point between the surfaces. The point on each surface lies half the separation from that
/// mid-point along the normal (`p1 = m - n s / 2`, `p2 = m + n s / 2`), and is stored in its
/// collider's frame like rapier's `local_p1` / `local_p2`. The core welds a body's colliders into
/// one compound and reports the child collider directly, so there is no sub-shape pose.
pub(crate) fn contact_pairs(physics: &PhysicsWorld, only: Option<ColliderHandle>) -> Vec<PairView> {
    let _span = tracing::trace_span!("phys_v2.contact_pairs").entered();
    let state = &physics.backend.v2;
    let by_core = mirrors_by_id(state);
    let child = |body: CoreBodyId, index: i32| -> Option<ColliderHandle> {
        by_core
            .get(body.index())
            .copied()
            .flatten()?
            .children
            .get(index.max(0) as usize)
            .copied()
    };
    let local = |collider: ColliderHandle, p: regia_phys_core::Vec3| -> Option<Vec3> {
        let (t, r) = from_rapier_pose(physics.colliders.get(collider)?.position());
        Some(r.inverse() * (from_rapier_vec3(rv(p)) - t))
    };
    let mut out = Vec::new();
    for contact in state.world.touching_pairs() {
        let (Some(a), Some(b)) = (
            child(contact.body_a, contact.child_a),
            child(contact.body_b, contact.child_b),
        ) else {
            continue;
        };
        if a == b || only.is_some_and(|c| c != a && c != b) {
            continue;
        }
        // The core keeps each contact in its own shape order (higher-ranked shape kind first), and
        // `touching_pairs` sorts the bodies by id. Anchors are relative to shape A's body, and the
        // normal must turn around when shape A is `body_b`, so it points from `a` to `b`.
        let (shape_a_body, sign) = if contact.flipped {
            (contact.body_b, -1.0)
        } else {
            (contact.body_a, 1.0)
        };
        let center_a = state.world.center_of_mass(shape_a_body);
        let mut manifolds = Vec::new();
        for (child_a, child_b, list) in state.world.contacts_between(contact.body_a, contact.body_b) {
            if child_a != contact.child_a || child_b != contact.child_b {
                continue;
            }
            for manifold in list {
                let n = manifold.normal.scale(sign);
                let mut points = Vec::with_capacity(manifold.point_count);
                for point in manifold.points() {
                    let mid = center_a + point.anchor_a;
                    let half = n.scale(0.5 * point.separation);
                    let (Some(local_p1), Some(local_p2)) = (local(a, mid - half), local(b, mid + half))
                    else {
                        continue;
                    };
                    points.push(PointView {
                        local_p1,
                        local_p2,
                        dist: point.separation,
                        impulse: point.total_normal_impulse,
                    });
                }
                manifolds.push(ManifoldView {
                    normal: from_rapier_vec3(rv(n)),
                    subshape1: None,
                    points,
                });
            }
        }
        out.push(PairView {
            collider1: a,
            collider2: b,
            active: true,
            manifolds,
        });
    }
    out
}
