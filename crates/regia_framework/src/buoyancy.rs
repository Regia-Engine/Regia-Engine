// SPDX-License-Identifier: MPL-2.0
//! The physics bridge of the floating bodies (spec 87 § 5.2, ADR-1828): [`BuoyancyPlugin`] turns
//! each dynamic body's [`Floater`] (`regia_terrain::water_body::float`) into its
//! [`regia_physics::ExternalForce`] every fixed step. It lives here because layer-2 systems
//! (terrain's water, physics) do not depend on each other (`docs/02-architecture.md` § 1).
//!
//! ```text
//! FixedUpdate: advance_water_clock → tick_contact_ripples → apply_buoyancy
//!              → apply_hull_buoyancy → emit_wading_ripples → emit_splash_ripples → PhysicsStep
//! ```
//!
//! [`apply_hull_buoyancy`] is the same bridge for a [`HullFloater`]: the water force only (rapier
//! applies weight), read from the wake field, and no wake of its own. A body that also has a
//! [`Floater`] keeps the sphere result.
//!
//! The force is computed from the pose, velocities and center of mass the last step left in the
//! rapier world, against the world surface query ([`WaterQuery`], shore switch included).
//! The bridge owns the floater's `ExternalForce` while the body is in the water: a host force on
//! the same body is replaced (put it on a jointed body instead). The step the body leaves the
//! water (no sphere touches it), the bridge removes the force it wrote, so the body falls under
//! gravity alone; a dry body gets no `ExternalForce` from it. Each body is independent of the
//! others, so the iteration order does not change the result.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_physics::convert::{from_rapier_pose, from_rapier_vec3};
use regia_physics::{BodyKind, ExternalForce, PhysicsStep, PhysicsWorld, RigidBody, RigidBodyHandle};

use regia_terrain::water_body::contact_ripples::{
    ContactRippleField, Wading, WaterSplash, tick_contact_ripples,
};
use regia_terrain::water_body::float::{FloatForces, FloatPose, Floater, FloaterState, float_forces};
use regia_terrain::water_body::hull_water::{
    HullFloater, HullFloaterState, HullPose, HullWaterForces, HullWaterPlane, hull_water_forces,
};
use regia_terrain::water_body::plugin::advance_water_clock;
use regia_terrain::water_body::query::WaterQuery;
use regia_terrain::water_body::wake::{WakeField, WakeTrail, should_inject};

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
                    apply_buoyancy,
                    apply_hull_buoyancy,
                    emit_wading_ripples,
                    emit_splash_ripples,
                )
                    .chain()
                    .after(advance_water_clock)
                    .before(PhysicsStep),
            );
    }
}

/// Body query of [`apply_buoyancy`].
type FloaterQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Floater,
        &'static RigidBody,
        &'static RigidBodyHandle,
        Option<&'static mut ExternalForce>,
        Option<&'static mut FloaterState>,
        Option<&'static mut WakeTrail>,
    ),
>;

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
    for (entity, floater, body, handle, force, state, mut trail) in &mut floaters {
        if body.kind != BodyKind::Dynamic {
            continue;
        }
        let Some(rb) = physics.bodies.get(handle.to_handle()) else {
            continue;
        };
        let (position, rotation) = from_rapier_pose(rb.position());
        let pose = FloatPose {
            position,
            rotation,
            center_of_mass: from_rapier_vec3(rb.center_of_mass()),
            linear_velocity: from_rapier_vec3(rb.linvel()),
            angular_velocity: from_rapier_vec3(rb.angvel()),
        };
        // The float forces read the same waked surface the injection writes, so the wake is passed
        // in from the mutable field rather than held inside `WaterQuery` (which would clash with the
        // `ResMut` here).
        let wake = wake_on.then_some(&*wake_field);
        let out = float_forces(
            floater,
            &pose,
            |x, z| water.surface(x, z, wake).map(|(_, s)| s),
            g,
        );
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
            // ADR-15176: a wet body moving through the water leaves a wake. The injection is gated
            // by horizontal travel, so a resting body stops adding energy and the field decays.
            if wake_on
                && let Some(new_trail) = inject_wake(&mut wake_field, &pose, &out, tick, trail.as_deref_mut())
            {
                commands.entity(entity).insert(new_trail);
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
}

/// Injects one wake patch when `pose` has traveled [`regia_terrain::water_body::wake::WAKE_SPACING`]
/// from its last patch, using the body's horizontal speed and its submerged share. Returns the
/// floater's first [`WakeTrail`] to insert when it had none yet, so the bridge stores the trail the
/// very first wet step (a missing trail means there is no last patch, so that step seeds one). The
/// travel gate is what stops a resting body injecting forever: it never advances, so it never
/// crosses the spacing.
fn inject_wake(
    wake_field: &mut WakeField,
    pose: &FloatPose,
    out: &FloatForces,
    tick: u64,
    trail: Option<&mut WakeTrail>,
) -> Option<WakeTrail> {
    let rel = [pose.linear_velocity.x, pose.linear_velocity.z];
    let speed = (rel[0] * rel[0] + rel[1] * rel[1]).sqrt();
    let pos = [pose.position.x, pose.position.z];
    if !trail.as_deref().is_none_or(|t| should_inject(t, pos)) {
        return None;
    }
    let dir = if speed > 1.0e-3 {
        [rel[0] / speed, rel[1] / speed]
    } else {
        [0.0, 0.0]
    };
    wake_field.inject(pos, dir, speed, out.submerged_fraction, tick);
    let next = WakeTrail {
        last_pos: pos,
        last_tick: tick,
    };
    match trail {
        Some(t) => {
            *t = next;
            None
        }
        None => Some(next),
    }
}

/// Body query of [`apply_hull_buoyancy`]. A [`Floater`] on the same entity keeps the sphere path.
type HullFloaterQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static HullFloater,
        &'static RigidBody,
        &'static RigidBodyHandle,
        Option<&'static mut ExternalForce>,
        Option<&'static mut HullFloaterState>,
    ),
    Without<Floater>,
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
    for (entity, floater, body, handle, force, state) in &mut floaters {
        if body.kind != BodyKind::Dynamic {
            continue;
        }
        let Some(rb) = physics.bodies.get(handle.to_handle()) else {
            continue;
        };
        let (position, rotation) = from_rapier_pose(rb.position());
        let origin = position.to_array();
        let q = [rotation.x, rotation.y, rotation.z, rotation.w];
        let rotation_q = if q.iter().all(|c| c.is_finite()) {
            q
        } else {
            [0.0, 0.0, 0.0, 1.0]
        };
        let com_world = from_rapier_vec3(rb.center_of_mass());
        let local = (rotation.inverse() * (com_world - position)).to_array();
        let center_of_mass = if local.iter().all(|c| c.is_finite()) {
            local
        } else {
            [0.0; 3]
        };
        let linear = from_rapier_vec3(rb.linvel()).to_array();
        let angular = from_rapier_vec3(rb.angvel()).to_array();
        let (out, surface_y) = match water.surface(origin[0], origin[2], wake) {
            Some((_, surface))
                if surface.height.is_finite()
                    && surface.miss.is_finite()
                    && surface.normal.iter().all(|c| c.is_finite())
                    && surface.velocity.iter().all(|c| c.is_finite()) =>
            {
                let pose = HullPose {
                    position: origin,
                    rotation: rotation_q,
                    center_of_mass,
                    linear_velocity: linear,
                    angular_velocity: angular,
                };
                let plane = HullWaterPlane::from_surface(surface.height, surface.normal, surface.velocity);
                let forces =
                    hull_water_forces(&floater.hulls, &pose, &plane, floater.fluid_density, rb.mass(), g);
                (forces, Some(surface.height))
            }
            _ => (HullWaterForces::default(), None),
        };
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

/// Feet under a moving body stir the surface (ADR-16548). Static bodies are skipped. The sprite
/// is render-only: this system does not write a force or a wake.
pub fn emit_wading_ripples(
    mut contact: ResMut<ContactRippleField>,
    physics: Res<PhysicsWorld>,
    water: WaterQuery,
    wake_field: Option<Res<WakeField>>,
    bodies: Query<(Entity, &Wading, &RigidBody, &RigidBodyHandle)>,
) {
    let wake = wake_field.as_deref();
    for (entity, wading, body, handle) in &bodies {
        if body.kind == BodyKind::Static {
            continue;
        }
        let Some(rb) = physics.bodies.get(handle.to_handle()) else {
            continue;
        };
        let (position, _) = from_rapier_pose(rb.position());
        let linear = from_rapier_vec3(rb.linvel());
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
    bodies: Query<(Entity, &WaterSplash, &RigidBody, &RigidBodyHandle)>,
) {
    let wake = wake_field.as_deref();
    for (entity, splash, body, handle) in &bodies {
        if body.kind == BodyKind::Static {
            continue;
        }
        let Some(rb) = physics.bodies.get(handle.to_handle()) else {
            continue;
        };
        let (position, _) = from_rapier_pose(rb.position());
        let linear = from_rapier_vec3(rb.linvel());
        let Some((_, surface)) = water.surface(position.x, position.z, wake) else {
            continue;
        };
        if !surface.height.is_finite() {
            continue;
        }
        let mass = if splash.mass > 0.0 { splash.mass } else { rb.mass() };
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
