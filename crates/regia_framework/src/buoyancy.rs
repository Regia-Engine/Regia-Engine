// SPDX-License-Identifier: MPL-2.0
//! The physics bridge of the floating bodies (spec 87 § 5.2, ADR-1828): [`BuoyancyPlugin`] turns
//! each dynamic body's [`Floater`] (`regia_terrain::water_body::float`) into its
//! [`regia_physics::ExternalForce`] every fixed step. It lives here because layer-2 systems
//! (terrain's water, physics) do not depend on each other (`docs/02-architecture.md` § 1).
//!
//! ```text
//! FixedUpdate: advance_water_clock → tick_contact_ripples → release_floater_forces
//!              → float_sidecar_bodies → apply_hull_buoyancy → apply_buoyancy
//!              → update_object_wetness → emit_wading_ripples → emit_splash_ripples
//!              → PhysicsStep
//! ```
//!
//! [`update_object_wetness`] turns the submerged fraction the two bridges just computed into the
//! cosmetic [`ObjectWetness`] of each floating body (spec 99 § 18.6). Nothing here reads it back.
//!
//! [`float_sidecar_bodies`] gives a [`HullFloater`] to each `AuthoredCollision` body whose glTF has
//! a physics sidecar, so the physics sidecar density field sets both its mass and its draft
//! (ADR-17009).
//!
//! [`apply_hull_buoyancy`] is the same bridge for a [`HullFloater`]: the water force only (the
//! solver applies weight), read from the wake field, and no wake of its own. A body that also has a
//! [`Floater`] keeps the sphere result.
//!
//! The force is computed from the pose, velocities and center of mass the last step left in the
//! physics world, against the world surface query ([`WaterQuery`], shore switch included).
//! The bridge owns the floater's `ExternalForce` while the body is in the water: a host force on
//! the same body is replaced (put it on a jointed body instead). The step the body leaves the
//! water (no sphere touches it), the bridge removes the force it wrote, so the body falls under
//! gravity alone; a dry body gets no `ExternalForce` from it. Each body is independent of the
//! others, so the iteration order does not change the result.
//!
//! A body with an [`ExactHullFloater`] (`regia_terrain::water_body::hull_float`, ADR-16720) goes through
//! the same bridge with the exact submerged volume of its hull in place of the spheres, also when
//! it carries a [`Floater`] too. It leaves one wake, at the body, where a sphere floater leaves one
//! per wet sphere. [`hull_floater`] makes one from a collider's shape.

mod conversion;
pub use conversion::{FloaterComparison, FloaterConversionError, FloaterTrial, HullSource};

use crate::fluid_water::WaterQuerySampler;
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_detsim::math as det_math;
use regia_physics::convex_decomposition::convex_hull_of_points;
use regia_physics::step::shape_axis_rotation;
use regia_physics::{
    BodyHandle, BodyKind, BodySnapshot, Collider, ColliderShape, ExternalForce, PhysicsSidecarStatus,
    PhysicsStep, PhysicsWorld, RigidBody,
};
use regia_scene::weather::ObjectWetness;

use regia_terrain::water_body::contact_ripples::{
    ContactRippleField, Wading, WaterSplash, tick_contact_ripples,
};
use regia_terrain::water_body::float::{
    FloatContact, FloatPose, Floater, FloaterState, MAX_FLOAT_POINTS, SEA_WATER_DENSITY, float_forces,
    float_forces_with_contacts,
};
use regia_terrain::water_body::hull_float::{
    HullFloater as ExactHullFloater, MAX_HULL_VERTICES, sampled_hull_forces,
};
use regia_terrain::water_body::hull_water::{
    HullFloater, HullFloaterState, HullMesh, HullPose, HullWaterForces, HullWaterPlane, MAX_HULL_VERTS,
    MAX_HULLS, hull_water_forces,
};
use regia_terrain::water_body::plugin::advance_water_clock;
use regia_terrain::water_body::query::WaterQuery;
use regia_terrain::water_body::wake::{WakeField, WakeTrail, should_inject};
use smallvec::SmallVec;

/// Component presence in precedence order. Shell air loads are independent of this choice.
pub(crate) type FloaterFlags = (Has<ExactHullFloater>, Has<Floater>, Has<HullFloater>);

/// The component that supplies the liquid load for this step (spec 87 § 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuoyancyOwner {
    /// Exact convex displacement with the sphere bridge's drag and wake.
    ExactHull,
    /// Sample spheres.
    Sphere,
    /// One or more hulls with the hull-water drag law.
    Hull,
    /// Surface patches supply displacement, drag, lift and water entry.
    Shell,
}

/// Which liquid load runs and whether more than one component requests it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct BuoyancyChoice {
    /// No owner means no buoyancy component or enabled shell.
    pub owner: Option<BuoyancyOwner>,
    /// Stable diagnostic code for an over-specified body.
    pub problem: Option<&'static str>,
}

pub(crate) fn choose_buoyancy((exact, sphere, hull): (bool, bool, bool), shell: bool) -> BuoyancyChoice {
    let mut present = [
        (exact, BuoyancyOwner::ExactHull),
        (sphere, BuoyancyOwner::Sphere),
        (hull, BuoyancyOwner::Hull),
        (shell, BuoyancyOwner::Shell),
    ]
    .into_iter()
    .filter_map(|(set, owner)| set.then_some(owner));
    BuoyancyChoice {
        owner: present.next(),
        problem: present.next().map(|_| "multiple_buoyancy_models"),
    }
}

/// Returns the same choice used by the force systems. A disabled shell does not compete.
/// An aircraft's controller supplies its shell in place of a standalone shell component.
#[must_use]
pub fn buoyancy_owner(world: &World, entity: Entity) -> BuoyancyChoice {
    use regia_physics::aero::{AircraftController, shell_body::AeroShellBody};
    let shell = match world.get::<AircraftController>(entity) {
        Some(controller) => controller.aircraft.shell().is_some(),
        None => world.get::<AeroShellBody>(entity).is_some_and(|s| s.enabled),
    };
    choose_buoyancy(
        (
            world.get::<ExactHullFloater>(entity).is_some(),
            world.get::<Floater>(entity).is_some(),
            world.get::<HullFloater>(entity).is_some(),
        ),
        shell,
    )
}

/// Adds [`apply_buoyancy`] to `FixedUpdate`, after the water clock and before the physics step.
/// Needs `regia_physics::PhysicsPlugin`; the water bodies come from any host (with or without
/// `regia_terrain::WaterPlugin`: without it the clock stays at tick 0).
#[derive(Default)]
pub struct BuoyancyPlugin;

impl Plugin for BuoyancyPlugin {
    fn build(&self, app: &mut App) {
        // The wake field is inserted here too, so the bridge can inject even when the app does not
        // add `regia_terrain::WaterPlugin` (which also inserts it; `init_resource` is idempotent).
        app.init_resource::<WakeField>()
            .init_resource::<ContactRippleField>()
            .add_systems(
                FixedUpdate,
                (
                    tick_contact_ripples,
                    release_floater_forces,
                    float_sidecar_bodies,
                    // Hull queries also read the history from the start of this step.
                    apply_hull_buoyancy,
                    apply_buoyancy,
                    update_object_wetness,
                    emit_wading_ripples,
                    emit_splash_ripples,
                )
                    .chain()
                    .after(advance_water_clock)
                    .before(PhysicsStep),
            );
    }
}

/// Wake spacing per sphere of a [`Floater`], or one entry for an [`ExactHullFloater`]. The public
/// [`WakeTrail`] is the center of the body when it last emitted a wake; a hull reads its spacing
/// from there, and one that gets wet at rest starts it there without a ring.
#[derive(Component, Default)]
pub struct PointWakeTrails(SmallVec<[WakeTrail; 8]>);

/// Contact that passed the travel gate. Keep it out of the sampled field until
/// every body has read the same history for this step.
struct WakeEmission {
    body: Entity,
    contact: FloatContact,
    speed: f32,
}

/// Bodies whose sidecar was read since the last step and that no host gave a floater.
type NewSidecarBody = (
    Added<PhysicsSidecarStatus>,
    Without<Floater>,
    Without<ExactHullFloater>,
    Without<HullFloater>,
);

/// Inserts a sea-water [`HullFloater`], built from the [`Collider`], on each dynamic body whose
/// physics sidecar gave a density. A host that removes it, or changes its `fluid_density`, is not
/// overridden: a body is looked at once.
pub fn float_sidecar_bodies(
    mut commands: Commands,
    bodies: Query<(Entity, &PhysicsSidecarStatus, &RigidBody, &Collider), NewSidecarBody>,
) {
    for (entity, status, body, collider) in &bodies {
        if body.kind != BodyKind::Dynamic || !matches!(status, PhysicsSidecarStatus::Applied { .. }) {
            continue;
        }
        let hulls = collider_hulls(collider);
        if hulls.is_empty() {
            tracing::warn!(
                ?entity,
                "a body with a physics sidecar has no closed collider shape: it does not float"
            );
            continue;
        }
        commands.entity(entity).insert(HullFloater {
            hulls,
            fluid_density: SEA_WATER_DENSITY,
        });
    }
}

/// The closed convex hulls of a collider in the body frame, at most [`MAX_HULLS`]. Boxes and convex
/// shapes are exact; round shapes are tessellated and scaled to their own volume, so the draft does
/// not depend on the tessellation. Triangle meshes and height fields enclose nothing here.
fn collider_hulls(collider: &Collider) -> Vec<HullMesh> {
    let place = |outer: (Vec3, Quat), inner: &regia_scene::Transform| {
        (outer.0 + outer.1 * inner.translation, outer.1 * inner.rotation)
    };
    let root = place((Vec3::ZERO, Quat::IDENTITY), &collider.offset);
    match &collider.shape {
        ColliderShape::Compound { shapes } => shapes
            .iter()
            .filter_map(|(offset, shape)| shape_hull(shape, place(root, offset)))
            .take(MAX_HULLS)
            .collect(),
        shape => shape_hull(shape, root).into_iter().collect(),
    }
}

/// Segments around the axis of a tessellated round shape, and half-steps of its profile from pole to pole.
const ROUND_SEGMENTS: usize = 12;

/// One shape's closed hull at a body-frame position and rotation, or `None` when it encloses no
/// volume. The transcendentals are the pinned ones, as in the hull water force, so every platform
/// builds the same vertices.
fn shape_hull(shape: &ColliderShape, (translation, rotation): (Vec3, Quat)) -> Option<HullMesh> {
    use std::f32::consts::{PI, TAU};
    // Points of a +Y-aligned shape, and the volume to scale the hull to when it is a tessellation.
    let ring = |points: &mut Vec<Vec3>, radius: f32, y: f32| {
        points.extend((0..ROUND_SEGMENTS).map(|i| {
            let (sin, cos) = det_math::sin_cos(TAU * i as f32 / ROUND_SEGMENTS as f32);
            Vec3::new(radius * cos, y, radius * sin)
        }));
    };
    // A sphere of `radius` cut at its equator and pulled apart by `half_height`.
    let capsule = |radius: f32, half_height: f32| {
        let mut points = vec![
            Vec3::Y * (half_height + radius),
            Vec3::NEG_Y * (half_height + radius),
        ];
        for i in 1..ROUND_SEGMENTS / 2 {
            let (sin, cos) = det_math::sin_cos(PI * i as f32 / ROUND_SEGMENTS as f32);
            ring(&mut points, radius * sin, half_height + radius * cos);
            ring(&mut points, radius * sin, -half_height - radius * cos);
        }
        ring(&mut points, radius, half_height);
        if half_height > 0.0 {
            ring(&mut points, radius, -half_height);
        }
        points
    };
    let ball = |radius: f32| 4.0 / 3.0 * PI * radius * radius * radius;
    let (points, exact_volume) = match shape {
        ColliderShape::Box { half_extents: h } => {
            let corner = |i: u32| {
                let side = |bit: u32| if i & bit == 0 { -1.0 } else { 1.0 };
                Vec3::new(h.x * side(1), h.y * side(2), h.z * side(4))
            };
            ((0..8).map(corner).collect(), None)
        }
        ColliderShape::ConvexHull { points } => (points.clone(), None),
        ColliderShape::Sphere { radius } => (capsule(*radius, 0.0), Some(ball(*radius))),
        ColliderShape::Capsule {
            half_height, radius, ..
        } => (
            capsule(*radius, *half_height),
            Some(ball(*radius) + TAU * radius * radius * half_height),
        ),
        ColliderShape::Cylinder {
            half_height, radius, ..
        } => {
            let mut points = Vec::new();
            ring(&mut points, *radius, *half_height);
            ring(&mut points, *radius, -*half_height);
            (points, Some(TAU * radius * radius * half_height))
        }
        ColliderShape::Cone {
            half_height, radius, ..
        } => {
            let mut points = vec![Vec3::Y * *half_height];
            ring(&mut points, *radius, -*half_height);
            (points, Some(TAU / 3.0 * radius * radius * half_height))
        }
        ColliderShape::Compound { .. }
        | ColliderShape::TriMesh { .. }
        | ColliderShape::HeightField { .. } => {
            return None;
        }
    };
    let hull = convex_hull_of_points(&points, MAX_HULL_VERTS as u32)?;
    let scale = exact_volume.map_or(1.0, |volume| det_math::cbrt(volume / hull.volume()));
    let rotation = rotation * shape_axis_rotation(shape);
    let vertices: Vec<[f32; 3]> = hull
        .vertices
        .iter()
        .map(|v| (translation + rotation * (*v * scale)).to_array())
        .collect();
    let indices: Vec<u32> = hull.triangles.iter().flatten().copied().collect();
    HullMesh::from_triangles(&vertices, &indices).ok()
}

type PreviousFloaters<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        FloaterFlags,
        AnyOf<(&'static FloaterState, &'static HullFloaterState)>,
        Option<&'static ExternalForce>,
    ),
>;

// ExternalForce persists between steps. A removed floater cannot clear its last wet
// force through its usual query. Preserve a replacement written by another system.
fn release_floater_forces(mut commands: Commands, previous: PreviousFloaters) {
    let _span = tracing::debug_span!("release_floater_forces").entered();
    for (entity, flags, (single, multi), current) in &previous {
        let owner = choose_buoyancy(flags, false).owner;
        let matches = |force: [f32; 3], torque: [f32; 3]| {
            current.is_some_and(|f| f.force.to_array() == force && f.torque.to_array() == torque)
        };
        if let Some(state) = single
            && !matches!(owner, Some(BuoyancyOwner::ExactHull | BuoyancyOwner::Sphere))
        {
            commands
                .entity(entity)
                .remove::<(FloaterState, WakeTrail, PointWakeTrails)>();
            if state.forces.wet_points > 0 && matches(state.forces.force, state.forces.torque) {
                commands.entity(entity).remove::<ExternalForce>();
            }
        }
        if let Some(state) = multi
            && owner != Some(BuoyancyOwner::Hull)
        {
            commands.entity(entity).remove::<HullFloaterState>();
            if state.submerged_volume > 0.0 && matches(state.force, state.torque) {
                commands.entity(entity).remove::<ExternalForce>();
            }
        }
    }
}

/// Body query of [`apply_buoyancy`].
type FloaterQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        AnyOf<(&'static Floater, &'static ExactHullFloater)>,
        &'static BodyHandle,
        Option<&'static mut ExternalForce>,
        Option<&'static mut FloaterState>,
        Option<&'static mut WakeTrail>,
        Option<&'static mut PointWakeTrails>,
    ),
>;

/// The exact floater of a collider's shape: a box, or the convex hull of a point cloud (thinned to
/// [`MAX_HULL_VERTICES`] vertices when it has more, which keeps it inside the full hull). `None` for
/// every other shape and for points that enclose no volume.
///
/// The hull is in the shape's own frame, which is the body's frame for a collider on the body
/// itself; move the vertices for a shape placed elsewhere on the body. Density is fresh water's and
/// drag is 0: set the drag, or the body bobs without coming to rest.
///
/// ```
/// use regia_core::math::Vec3;
/// use regia_framework::buoyancy::hull_floater;
/// use regia_physics::ColliderShape;
///
/// let raft = ColliderShape::Box { half_extents: Vec3::new(1.0, 0.25, 2.0) };
/// let mut hull = hull_floater(&raft).expect("a box has a hull");
/// hull.linear_drag = 2000.0;
/// assert!((hull.volume() - 4.0).abs() < 1.0e-5);
/// assert!(hull_floater(&ColliderShape::Sphere { radius: 1.0 }).is_none());
/// ```
#[must_use]
pub fn hull_floater(shape: &ColliderShape) -> Option<ExactHullFloater> {
    let hull = match shape {
        ColliderShape::Box { half_extents } => ExactHullFloater::cuboid(half_extents.to_array()),
        ColliderShape::ConvexHull { points } => {
            let hull = convex_hull_of_points(points, MAX_HULL_VERTICES as u32)?;
            ExactHullFloater::new(hull.vertices.iter().map(Vec3::to_array).collect(), hull.triangles)
        }
        _ => return None,
    };
    (hull.volume() > 0.0).then_some(hull)
}

/// Writes every dynamic floater's buoyancy and drag as its `ExternalForce`, its
/// [`FloaterState`] (span `water_buoyancy`) and its wake into the [`WakeField`] (ADR-15176);
/// removes that `ExternalForce` the step the body leaves the water.
pub fn apply_buoyancy(
    mut commands: Commands,
    physics: Res<PhysicsWorld>,
    gravity: Option<Res<regia_physics::Gravity>>,
    water: WaterQuery,
    mut wake_field: ResMut<WakeField>,
    settings: Option<Res<regia_terrain::WaterSettings>>,
    mut floaters: FloaterQuery,
) {
    let _span = tracing::debug_span!("water_buoyancy").entered();
    let g = gravity.map_or(9.81, |g| -g.0.y);
    let tick = water.clock().tick;
    let wake_on = settings.as_deref().is_none_or(|s| s.wake);
    let origin = water.origin();
    let mut pending = SmallVec::<[FloatContact; MAX_FLOAT_POINTS]>::new();
    let mut emissions = SmallVec::<[WakeEmission; 16]>::new();
    for (entity, (floater, hull), handle, force, state, trail, points) in &mut floaters {
        // An aircraft owns its chassis directly and has a handle without a RigidBody component.
        let Some(rb) = physics.body_snapshot(*handle) else {
            continue;
        };
        if rb.kind != BodyKind::Dynamic {
            continue;
        }
        let pose = float_pose(&rb);
        // The float forces read the same waked surface the injection writes, so the wake is passed
        // in from the mutable field rather than held inside `WaterQuery` (which would clash with the
        // `ResMut` here).
        let wake = wake_on.then_some(&*wake_field);
        pending.clear();
        let choice = choose_buoyancy((hull.is_some(), floater.is_some(), false), false);
        let (out, contacts) = match (choice.owner, hull, floater) {
            (Some(BuoyancyOwner::ExactHull), Some(hull), _) => {
                let sampler = WaterQuerySampler::new(&water, wake, hull.fluid_density, true);
                let out = sampled_hull_forces(hull, &pose, |x, z| sampler.surface(x, z), g);
                // One volume leaves one wake, at the body and with its own velocity.
                if wake_on && out.wet_points > 0 {
                    pending.push(FloatContact {
                        index: 0,
                        position: [pose.position.x, pose.position.z],
                        relative: [pose.linear_velocity.x, pose.linear_velocity.z],
                        share: out.submerged_fraction,
                    });
                }
                (out, 1)
            }
            (Some(BuoyancyOwner::Sphere), _, Some(floater)) => {
                let out = float_forces_with_contacts(
                    floater,
                    &pose,
                    |x, z| water.surface(x, z, wake).map(|(_, s)| s),
                    g,
                    |contact| {
                        if wake_on {
                            pending.push(contact)
                        }
                    },
                );
                (out, floater.points.len().min(MAX_FLOAT_POINTS))
            }
            _ => continue,
        };
        // Spec 87 § 5.2: the bridge removes the force it wrote when the body leaves the water.
        // `was_wet` means the last step wrote a wet force, so a force a host puts on a body that
        // stays dry is left alone.
        let was_wet = state.as_ref().is_some_and(|s| s.forces.wet_points > 0);
        if out.wet_points == 0 {
            if was_wet && force.is_some() {
                commands.entity(entity).remove::<ExternalForce>();
            }
        } else {
            let next = ExternalForce {
                force: Vec3::from_array(out.force),
                torque: Vec3::from_array(out.torque),
            };
            match force {
                Some(mut current) => {
                    current.set_if_neq(next);
                }
                None => {
                    commands.entity(entity).insert(next);
                }
            }
            if wake_on {
                let mut fresh = PointWakeTrails::default();
                let mut points = points;
                let trails = points.as_deref_mut().unwrap_or(&mut fresh);
                trails.0.resize(contacts, WakeTrail::default());
                // A hull has one contact at its center, so the public trail is its spacing too.
                let exact = choice.owner == Some(BuoyancyOwner::ExactHull);
                if exact && let Some(trail) = trail.as_deref() {
                    trails.0[0] = *trail;
                }
                let mut advanced = false;
                for contact in &pending {
                    let last = &mut trails.0[contact.index];
                    let pos = [contact.position[0] + origin[0], contact.position[1] + origin[2]];
                    let [vx, vz] = contact.relative;
                    let speed = (vx * vx + vz * vz).sqrt();
                    if !pos.iter().all(|c| c.is_finite()) {
                        continue;
                    }
                    if !speed.is_finite() || speed <= 1.0e-3 {
                        // A hull that gets wet at rest starts its travel there. Without this its
                        // first drift counts as travel and leaves a ring on calm water.
                        if exact && trail.is_none() {
                            *last = WakeTrail {
                                last_pos: pos,
                                last_tick: tick,
                            };
                            advanced = true;
                        }
                        continue;
                    }
                    if tick >= last.last_tick && !should_inject(last, pos) {
                        continue;
                    }
                    emissions.push(WakeEmission {
                        body: entity,
                        contact: FloatContact {
                            position: pos,
                            ..*contact
                        },
                        speed,
                    });
                    *last = WakeTrail {
                        last_pos: pos,
                        last_tick: tick,
                    };
                    advanced = true;
                }
                if advanced {
                    if points.is_none() {
                        commands.entity(entity).insert(fresh);
                    }
                    let next = WakeTrail {
                        last_pos: [pose.position.x + origin[0], pose.position.z + origin[2]],
                        last_tick: tick,
                    };
                    if let Some(mut trail) = trail {
                        *trail = next;
                    } else {
                        commands.entity(entity).insert(next);
                    }
                }
            }
        }
        let next_state = FloaterState { forces: out, tick };
        match state {
            Some(mut current) => *current = next_state,
            None => {
                commands.entity(entity).insert(next_state);
            }
        }
    }
    // Archetype moves must not decide the summation order or which ring is evicted.
    emissions.sort_unstable_by_key(|e| (e.body, e.contact.index));
    for emission in emissions {
        let c = emission.contact;
        wake_field.inject(c.position, c.relative, emission.speed, c.share, tick);
    }
}

/// The pose the sphere and exact hull forces read.
fn float_pose(rb: &BodySnapshot) -> FloatPose {
    FloatPose {
        position: rb.translation,
        rotation: rb.rotation,
        center_of_mass: rb.center_of_mass,
        linear_velocity: rb.linear_velocity,
        angular_velocity: rb.angular_velocity,
    }
}

/// The hull's pose, its water force and the surface height at its origin (`None` off the water).
fn hull_water(
    rb: &BodySnapshot,
    floater: &HullFloater,
    water: &WaterQuery,
    wake: Option<&WakeField>,
    g: f32,
) -> (HullPose, HullWaterForces, Option<f32>) {
    let (position, rotation) = (rb.translation, rb.rotation);
    let origin = position.to_array();
    let q = [rotation.x, rotation.y, rotation.z, rotation.w];
    let rotation_q = if q.iter().all(|c| c.is_finite()) {
        q
    } else {
        [0.0, 0.0, 0.0, 1.0]
    };
    let local = (rotation.inverse() * (rb.center_of_mass - position)).to_array();
    let center_of_mass = if local.iter().all(|c| c.is_finite()) {
        local
    } else {
        [0.0; 3]
    };
    let pose = HullPose {
        position: origin,
        rotation: rotation_q,
        center_of_mass,
        linear_velocity: rb.linear_velocity.to_array(),
        angular_velocity: rb.angular_velocity.to_array(),
    };
    let sampler = WaterQuerySampler::new(water, wake, floater.fluid_density, true);
    match sampler.surface(origin[0], origin[2]) {
        Some((surface, density)) => {
            let plane = HullWaterPlane::from_surface(surface.height, surface.normal, surface.velocity);
            let forces = hull_water_forces(&floater.hulls, &pose, &plane, density, rb.mass, g);
            (pose, forces, Some(surface.height))
        }
        None => (pose, HullWaterForces::default(), None),
    }
}

/// Body query of [`apply_hull_buoyancy`]. A [`Floater`] on the same entity keeps the sphere path.
type HullFloaterQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static HullFloater,
        FloaterFlags,
        &'static BodyHandle,
        Option<&'static mut ExternalForce>,
        Option<&'static mut HullFloaterState>,
    ),
>;

/// Writes every dynamic hull floater's water force as its `ExternalForce` and its
/// [`HullFloaterState`] (span `hull_water_buoyancy`).
///
/// The force does not include weight. The wake is read and not written. A contact ripple may be
/// recorded for the renderer (ADR-16548); that field is not read back into the force. A dry step
/// removes the force this bridge wrote on the previous wet step.
pub fn apply_hull_buoyancy(
    mut commands: Commands,
    physics: Res<PhysicsWorld>,
    gravity: Option<Res<regia_physics::Gravity>>,
    water: WaterQuery,
    wake_field: Option<Res<WakeField>>,
    mut contact: Option<ResMut<ContactRippleField>>,
    mut floaters: HullFloaterQuery,
) {
    let _span = tracing::debug_span!("hull_water_buoyancy").entered();
    let g = gravity.map_or(9.81, |g| -g.0.y);
    let tick = water.clock().tick;
    let wake = wake_field.as_deref();
    for (entity, floater, flags, handle, force, state) in &mut floaters {
        if choose_buoyancy(flags, false).owner != Some(BuoyancyOwner::Hull) {
            continue;
        }
        let Some(rb) = physics.body_snapshot(*handle) else {
            continue;
        };
        if rb.kind != BodyKind::Dynamic {
            continue;
        }
        let (pose, out, surface_y) = hull_water(&rb, floater, &water, wake, g);
        let (origin, linear) = (pose.position, pose.linear_velocity);
        if let (Some(contact), Some(y)) = (contact.as_deref_mut(), surface_y) {
            let prev = state.as_ref().map(|s| s.submerged_fraction).unwrap_or(0.0);
            let speed = (linear[0] * linear[0] + linear[2] * linear[2]).sqrt();
            contact.note_hull(
                entity.to_bits(),
                [origin[0], y, origin[2]],
                speed,
                out.submerged_fraction,
                prev,
            );
        }
        let wet = out.submerged_volume > 0.0;
        let was_wet = state.as_ref().is_some_and(|s| s.submerged_volume > 0.0);
        if wet {
            let next = ExternalForce {
                force: Vec3::from_array(out.force),
                torque: Vec3::from_array(out.torque),
            };
            match force {
                Some(mut current) => {
                    current.set_if_neq(next);
                }
                None => {
                    commands.entity(entity).insert(next);
                }
            }
        } else if was_wet && force.is_some() {
            commands.entity(entity).remove::<ExternalForce>();
        }
        let next_state = HullFloaterState {
            force: out.force,
            torque: out.torque,
            submerged_volume: out.submerged_volume,
            submerged_fraction: out.submerged_fraction,
            tick,
        };
        match state {
            Some(mut current) => *current = next_state,
            None => {
                commands.entity(entity).insert(next_state);
            }
        }
    }
}

/// Filter of [`update_object_wetness`]: no floater of any kind.
type NoFloater = (Without<Floater>, Without<ExactHullFloater>, Without<HullFloater>);

/// Body query of [`update_object_wetness`]: every body with a floater of any kind.
type WettableQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static RigidBody,
        &'static BodyHandle,
        AnyOf<(&'static ExactHullFloater, &'static Floater, &'static HullFloater)>,
        (Option<&'static FloaterState>, Option<&'static HullFloaterState>),
        Option<&'static mut ObjectWetness>,
    ),
>;

/// Keeps each floating body's [`ObjectWetness`] (spec 99 § 18.6, span `object_wetness`): the
/// submerged fraction this step, or the previous value halved every
/// `WaterSettings::dry_half_life_s`, whichever is larger.
///
/// The fraction of a dynamic body is the one [`apply_buoyancy`] or [`apply_hull_buoyancy`] stored
/// this step. The bridges skip a kinematic body (a remote body on a network client), so its
/// fraction is computed here from its pose, and no force is written. A static body only dries.
///
/// An entity with an [`ObjectWetness`] and no floater dries by itself. With a half-life of 0 no
/// component is inserted and the existing ones become 0.
#[allow(clippy::too_many_arguments)]
pub fn update_object_wetness(
    mut commands: Commands,
    physics: Res<PhysicsWorld>,
    water: WaterQuery,
    wake_field: Option<Res<WakeField>>,
    settings: Option<Res<regia_terrain::WaterSettings>>,
    time: Option<Res<FixedTime>>,
    mut floaters: WettableQuery,
    mut others: Query<&mut ObjectWetness, NoFloater>,
) {
    let _span = tracing::debug_span!("object_wetness").entered();
    let half_life = settings.as_deref().map_or_else(
        || regia_terrain::WaterSettings::default().dry_half_life_s,
        |s| s.dry_half_life_s,
    );
    let on = half_life.is_finite() && half_life > 0.0;
    let dt = time.map_or(1.0 / 60.0, |t| t.step().as_secs_f32());
    let wake = wake_field.as_deref();
    let float_wake = wake.filter(|_| settings.as_deref().is_none_or(|s| s.wake));
    for (entity, body, handle, (exact, sphere, hull), (state, hull_state), wetness) in &mut floaters {
        if !on && wetness.is_none() {
            continue;
        }
        let owner = choose_buoyancy((exact.is_some(), sphere.is_some(), hull.is_some()), false).owner;
        let immersion = match body.kind {
            _ if !on => 0.0,
            BodyKind::Static => 0.0,
            BodyKind::Dynamic if owner == Some(BuoyancyOwner::Hull) => {
                hull_state.map_or(0.0, |s| s.submerged_fraction)
            }
            BodyKind::Dynamic => state.map_or(0.0, |s| s.forces.submerged_fraction),
            // The forces are thrown away, so gravity 0 is as good as any.
            _ => physics
                .body_snapshot(*handle)
                .map_or(0.0, |rb| match (exact, sphere, hull) {
                    (Some(exact), ..) => {
                        let sampler = WaterQuerySampler::new(&water, float_wake, exact.fluid_density, true);
                        sampled_hull_forces(exact, &float_pose(&rb), |x, z| sampler.surface(x, z), 0.0)
                            .submerged_fraction
                    }
                    (None, Some(sphere), _) => {
                        let surface = |x, z| water.surface(x, z, float_wake).map(|(_, s)| s);
                        float_forces(sphere, &float_pose(&rb), surface, 0.0).submerged_fraction
                    }
                    (None, None, Some(hull)) => hull_water(&rb, hull, &water, wake, 0.0).1.submerged_fraction,
                    (None, None, None) => 0.0,
                }),
        };
        let current = wetness.as_deref().copied().unwrap_or_default();
        let next = current.step(immersion, half_life, dt);
        match wetness {
            Some(mut wetness) => {
                wetness.set_if_neq(next);
            }
            // Inserted on dry floaters too: it tells the renderer that a wet object may appear.
            None => {
                commands.entity(entity).insert(next);
            }
        }
    }
    for mut wetness in &mut others {
        let next = wetness.step(0.0, half_life, dt);
        wetness.set_if_neq(next);
    }
}

/// Feet under a moving body stir the surface (ADR-16548). Static bodies are skipped. The sprite
/// is render-only: this system does not write a force or a wake.
pub fn emit_wading_ripples(
    mut contact: ResMut<ContactRippleField>,
    physics: Res<PhysicsWorld>,
    water: WaterQuery,
    wake_field: Option<Res<WakeField>>,
    bodies: Query<(Entity, &Wading, &RigidBody, &BodyHandle)>,
) {
    let wake = wake_field.as_deref();
    for (entity, wading, body, handle) in &bodies {
        if body.kind == BodyKind::Static {
            continue;
        }
        let Some(rb) = physics.body_snapshot(*handle) else {
            continue;
        };
        let position = rb.translation;
        let linear = rb.linear_velocity;
        let feet_y = position.y - wading.feet_drop;
        let Some((_, surface)) = water.surface(position.x, position.z, wake) else {
            continue;
        };
        if !surface.height.is_finite() {
            continue;
        }
        let depth = surface.height - feet_y;
        let speed = (linear.x * linear.x + linear.z * linear.z).sqrt();
        contact.note_wading(
            entity.to_bits(),
            [position.x, surface.height, position.z],
            speed,
            depth,
        );
    }
}

/// One splash when a [`WaterSplash`] body crosses down through the surface (ADR-16548).
///
/// The crossing height is the rigid-body origin. Downward speed is the negation of the Y
/// velocity (positive when the body moves down). Static bodies are skipped. The sprite is
/// render-only.
pub fn emit_splash_ripples(
    mut contact: ResMut<ContactRippleField>,
    physics: Res<PhysicsWorld>,
    water: WaterQuery,
    wake_field: Option<Res<WakeField>>,
    bodies: Query<(Entity, &WaterSplash, &RigidBody, &BodyHandle)>,
) {
    let wake = wake_field.as_deref();
    for (entity, splash, body, handle) in &bodies {
        if body.kind == BodyKind::Static {
            continue;
        }
        let Some(rb) = physics.body_snapshot(*handle) else {
            continue;
        };
        let position = rb.translation;
        let linear = rb.linear_velocity;
        let Some((_, surface)) = water.surface(position.x, position.z, wake) else {
            continue;
        };
        if !surface.height.is_finite() {
            continue;
        }
        let mass = if splash.mass > 0.0 { splash.mass } else { rb.mass };
        contact.note_splash(
            entity.to_bits(),
            [position.x, surface.height, position.z],
            -linear.y,
            mass,
            position.y,
            surface.height,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_physics::ShapeAxis;
    use regia_scene::Transform;

    /// Round shapes displace their own volume, and a compound displaces the sum of its children.
    #[test]
    fn hulls_enclose_the_volume_of_the_collider() {
        use std::f32::consts::PI;
        let volume = |shape: ColliderShape| {
            let hulls = collider_hulls(&Collider {
                shape,
                offset: Transform::from_translation(Vec3::new(3.0, -1.0, 2.0)),
                ..Collider::default()
            });
            hulls.iter().map(HullMesh::volume).sum::<f32>()
        };
        let sphere = ColliderShape::Sphere { radius: 0.5 };
        let capsule = ColliderShape::Capsule {
            half_height: 1.0,
            radius: 0.2,
            axis: ShapeAxis::X,
        };
        let cylinder = ColliderShape::Cylinder {
            half_height: 0.5,
            radius: 0.4,
            axis: ShapeAxis::Y,
        };
        let cone = ColliderShape::Cone {
            half_height: 0.5,
            radius: 0.4,
            axis: ShapeAxis::Z,
        };
        let cube = ColliderShape::Box {
            half_extents: Vec3::new(1.0, 0.25, 1.0),
        };
        let compound = ColliderShape::Compound {
            shapes: vec![
                (Transform::from_translation(Vec3::Y), sphere.clone()),
                (Transform::from_translation(Vec3::X * 4.0), cube.clone()),
            ],
        };
        let ball = PI / 6.0;
        for (shape, want) in [
            (sphere, ball),
            (capsule, 4.0 / 3.0 * PI * 0.008 + PI * 0.04 * 2.0),
            (cylinder, PI * 0.16),
            (cone, PI * 0.16 / 3.0),
            (cube, 2.0),
            (compound, ball + 2.0),
        ] {
            let name = format!("{shape:?}");
            let got = volume(shape);
            assert!(
                (got - want).abs() <= 1.0e-3 * want,
                "{name}: {got} m³, want {want}"
            );
        }
    }

    #[test]
    fn an_open_shape_has_no_hull() {
        let quad = ColliderShape::TriMesh {
            vertices: vec![Vec3::ZERO, Vec3::X, Vec3::Z],
            indices: vec![[0, 1, 2]],
        };
        assert!(
            collider_hulls(&Collider {
                shape: quad,
                ..Collider::default()
            })
            .is_empty()
        );
    }
}
