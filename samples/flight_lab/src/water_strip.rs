// SPDX-License-Identifier: MIT-0
//! The water strip (`flight_lab --water-strip`). All three craft use the same mesh
//! for the visible boxes and the shell scan. Motors apply horizontal thrust at the
//! center of mass. The water supplies all vertical forces and steering moments.

use super::{merged_rotated_boxes, solid_material};
use regia::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::aircraft::AeroShellPlugin;
use regia_physics::aero::shell::{ShellError, ShellSource};
use regia_physics::aero::shell_body::{AeroShapes, AeroShellBody, HingedPart, ShellShape};
use regia_physics::{
    Collider, ColliderShape, ExternalForce, Mass, PhysicsPlugin, RigidBody, Velocity,
    sync_velocity_and_forces,
};
use regia_render::{Camera, ClearMode, DirectionalLight, MeshRenderer};
use regia_scene::Transform;
use regia_terrain::WaterPlugin;
use regia_terrain::water_body::{WaterBody, WaterLook};

/// Off-runway demonstration. Use `physics.aero_shell` on the named craft for patch loads.
pub struct WaterStripPlugin;

impl Plugin for WaterStripPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins((
            regia_scene::ScenePlugin,
            PhysicsPlugin,
            AeroShellPlugin,
            WaterPlugin,
        ))
        .add_systems(Startup, setup)
        .add_systems(FixedUpdate, drive.before(sync_velocity_and_forces))
        .add_systems(Update, follow);
    }
}

#[derive(Component)]
struct Cruise(f32);

#[derive(Component)]
struct FollowBoat;

#[derive(Clone, Copy)]
enum Craft {
    Boat,
    Seaplane,
    Submersible,
}

type Part = (Vec3, Vec3, Quat);

struct Design {
    name: &'static str,
    color: [f32; 4],
    parts: Vec<Part>,
    rudder: Option<HingedPart>,
    mass: f32,
    center: Vec3,
    inertia: Vec3,
    height: f32,
    velocity: Vec3,
    cruise: f32,
}

fn boat() -> Design {
    // A pair of shallow running surfaces below the bottom. The forward pair has
    // greater incidence and a slight V for a restoring moment in roll.
    let mut parts = vec![
        (
            Vec3::new(0.0, 0.25, 0.0),
            Vec3::new(0.6, 0.25, 2.0),
            Quat::IDENTITY,
        ),
        (
            Vec3::new(0.0, 0.62, 0.35),
            Vec3::new(0.34, 0.12, 0.42),
            Quat::IDENTITY,
        ),
        (
            Vec3::new(0.0, -0.06, 1.35),
            Vec3::new(0.72, 0.014, 0.22),
            Quat::from_rotation_x(0.035),
        ),
    ];
    for side in [-1.0, 1.0] {
        parts.push((
            Vec3::new(0.52 * side, -0.07, -0.45),
            Vec3::new(0.52, 0.015, 0.32),
            Quat::from_rotation_z(0.12 * side) * Quat::from_rotation_x(0.115),
        ));
    }
    Design {
        name: "Planing boat",
        color: [0.96, 0.24, 0.05, 1.0],
        parts,
        rudder: None,
        mass: 600.0,
        center: Vec3::new(0.0, 0.12, 0.0),
        inertia: Vec3::new(900.0, 800.0, 350.0),
        height: -0.095,
        velocity: Vec3::ZERO,
        cruise: 9.5,
    }
}

fn seaplane() -> Design {
    let mut parts = vec![
        (Vec3::ZERO, Vec3::new(0.28, 0.21, 1.85), Quat::IDENTITY),
        (
            Vec3::new(0.0, 0.22, -0.25),
            Vec3::new(3.4, 0.04, 0.54),
            Quat::IDENTITY,
        ),
        (
            Vec3::new(0.0, 0.15, 1.52),
            Vec3::new(1.15, 0.035, 0.29),
            Quat::IDENTITY,
        ),
        (
            Vec3::new(0.0, 0.43, 1.56),
            Vec3::new(0.035, 0.26, 0.28),
            Quat::IDENTITY,
        ),
    ];
    for x in [-1.0, 1.0] {
        parts.push((
            Vec3::new(x, -0.4, 0.0),
            Vec3::new(0.22, 0.18, 1.65),
            Quat::IDENTITY,
        ));
        parts.push((
            Vec3::new(x, -0.02, 0.0),
            Vec3::new(0.035, 0.25, 0.22),
            Quat::IDENTITY,
        ));
    }
    Design {
        name: "Twin float seaplane",
        color: [0.98, 0.79, 0.15, 1.0],
        parts,
        rudder: None,
        mass: 540.0,
        center: Vec3::new(0.0, -0.18, 0.0),
        inertia: Vec3::new(900.0, 1400.0, 1100.0),
        height: 0.74,
        velocity: Vec3::new(0.0, -0.8, -5.5),
        cruise: 0.0,
    }
}

fn submersible() -> Design {
    let rudder = HingedPart {
        center: Vec3::new(0.0, 0.0, 1.65),
        half_extents: Vec3::new(0.015, 0.4, 0.2),
        rotation: Quat::IDENTITY,
        origin: Vec3::new(0.0, 0.0, 1.45),
        axis: Vec3::Y,
        angle: 0.18,
    };
    Design {
        name: "Fin steering",
        color: [0.10, 0.75, 0.69, 1.0],
        parts: vec![
            (Vec3::ZERO, Vec3::new(0.2, 0.2, 2.0), Quat::IDENTITY),
            (
                Vec3::new(0.0, 0.0, 1.5),
                Vec3::new(0.6, 0.015, 0.2),
                Quat::IDENTITY,
            ),
            (
                Vec3::new(0.0, 0.0, 1.3),
                Vec3::new(0.015, 0.4, 0.15),
                Quat::IDENTITY,
            ),
            (rudder.center, rudder.half_extents, rudder.rotation),
        ],
        rudder: Some(rudder),
        mass: 656.0,
        center: Vec3::ZERO,
        inertia: Vec3::new(862.0, 862.0, 17.0),
        height: -3.0,
        velocity: Vec3::new(0.0, 0.0, -6.0),
        cruise: 6.0,
    }
}

fn launch(world: &mut World, kind: Craft, x: f32) -> Result<Entity, ShellError> {
    let mut design = match kind {
        Craft::Boat => boat(),
        Craft::Seaplane => seaplane(),
        Craft::Submersible => submersible(),
    };
    let mut source = ShellSource::new();
    for &(center, half, rotation) in &design.parts {
        source.add_box(center, half, rotation)?;
    }
    world.resource_mut::<AeroShapes>().insert(design.name, source);
    let shell = AeroShellBody {
        enabled: true,
        shape: ShellShape::Named(design.name.into()),
        parts: design.rudder.into_iter().collect(),
    };
    if let Some(rudder) = design.rudder
        && let Some(fin) = design.parts.last_mut()
    {
        let turn = Quat::from_rotation_y(rudder.angle);
        fin.0 = rudder.origin + turn * (rudder.center - rudder.origin);
        fin.2 = turn * rudder.rotation;
    }
    let entity = world
        .spawn((
            Name::new(design.name),
            Transform::from_translation(Vec3::new(x, design.height, 0.0)),
            RigidBody {
                can_sleep: false,
                ..RigidBody::dynamic()
            },
            Collider {
                shape: ColliderShape::Box {
                    half_extents: design.parts[0].1,
                },
                density: 0.0,
                ..Collider::default()
            },
            Mass::Explicit {
                mass: design.mass,
                center_of_mass: design.center,
                principal_inertia: design.inertia,
            },
            Velocity {
                linear: design.velocity,
                angular: Vec3::ZERO,
            },
            ExternalForce::default(),
            Cruise(design.cruise),
            shell,
            MeshRenderer::new(merged_rotated_boxes(&design.parts), solid_material(design.color)),
        ))
        .id();
    if matches!(kind, Craft::Boat) {
        world.entity_mut(entity).insert(FollowBoat);
    }
    Ok(entity)
}

fn drive(mut craft: Query<(&Cruise, &Transform, &Velocity, &mut ExternalForce)>) {
    for (target, transform, velocity, mut engine) in &mut craft {
        if target.0 <= 0.0 {
            continue;
        }
        let nose = transform.rotation * Vec3::NEG_Z;
        let forward = Vec3::new(nose.x, 0.0, nose.z).normalize_or(Vec3::NEG_Z);
        let error = target.0 - velocity.linear.dot(forward);
        engine.force = forward * (error * 4200.0).clamp(0.0, 9000.0);
    }
}

fn lake() -> WaterBody {
    WaterBody::plane([0.0; 3], [2000.0; 2], WaterLook::lake())
}

fn setup(world: &mut World) {
    world.spawn(lake());
    world.spawn((
        DirectionalLight {
            direction: [-0.4, -1.0, -0.3],
            color: [1.0, 0.96, 0.9],
            illuminance: 20_000.0,
            cast_shadows: true,
            static_shadow: false,
        },
        Transform::default(),
    ));
    world.spawn((
        Camera {
            near: 0.08,
            far: 2500.0,
            exposure_ev: Some(12.7),
            clear: ClearMode::Color([0.45, 0.62, 0.85, 1.0]),
            ..Camera::default()
        },
        Transform::default(),
    ));
    for (kind, x) in [
        (Craft::Seaplane, -7.0),
        (Craft::Submersible, 7.0),
        (Craft::Boat, 0.0),
    ] {
        if let Err(error) = launch(world, kind, x) {
            tracing::error!(%error, "water strip shape rejected");
        }
    }
}

fn follow(
    boat: Query<&Transform, With<FollowBoat>>,
    mut cameras: Query<&mut Transform, (With<Camera>, Without<FollowBoat>)>,
) {
    let Some(body) = boat.iter().next() else { return };
    for mut camera in &mut cameras {
        camera.translation = body.translation + Vec3::new(0.0, 6.0, 14.0);
        camera.rotation = Quat::from_rotation_x(-0.38);
    }
}

#[cfg(test)]
mod tests;
