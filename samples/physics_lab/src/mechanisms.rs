// SPDX-License-Identifier: MIT-0
//! Mechanical joints sample scene (`ADR-16716`): gear train, rack-and-pinion, 2:1 pulley lift
//! and motorized cubic Hermite path cart running in one deterministic headless physics app.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{
    Collider, ColliderShape, Joint, JointKind, JointNoContacts, PathControlPoint, PathMotorMode,
    PathRotationMode, PhysicsPlugin, PhysicsPose, PhysicsWorld, RigidBody, Velocity,
};
use regia_scene::Transform;

/// Configuration for [`run_mechanisms`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MechanismsConfig {
    /// Fixed 60 Hz steps to simulate.
    pub steps: u32,
}

impl Default for MechanismsConfig {
    fn default() -> Self {
        Self { steps: 120 }
    }
}

/// Entities spawned by [`build_mechanisms_app`].
#[derive(Clone, Debug)]
pub struct MechanismsEntities {
    /// Input 10-tooth gear.
    pub gear_pinion: Entity,
    /// Driven 30-tooth gear (`ratio = 3.0`).
    pub gear_wheel: Entity,
    /// Rotating pinion of the rack-and-pinion assembly.
    pub rack_pinion: Entity,
    /// Translating rack bar.
    pub rack_bar: Entity,
    /// Pulling counterweight on side A of the 2:1 pulley.
    pub pulley_counterweight: Entity,
    /// Lifted load on side B of the 2:1 pulley.
    pub pulley_load: Entity,
    /// Track owner carrying the Hermite path joint.
    pub path_track: Entity,
    /// Motorized cart riding along the Hermite path.
    pub path_cart: Entity,
}

/// Measurements from one deterministic run of the mechanical joints sample.
#[derive(Clone, Debug, PartialEq)]
pub struct MechanismsReport {
    /// Angular speed of the input gear about Z (rad/s).
    pub gear_pinion_omega: f32,
    /// Angular speed of the driven gear about Z (rad/s).
    pub gear_wheel_omega: f32,
    /// Linear travel of the rack bar along +X (m).
    pub rack_travel_x: f32,
    /// Vertical lift of the 2:1 pulley load (m, positive = lifted).
    pub pulley_load_lift_y: f32,
    /// Final spline fraction of the motorized Hermite path cart.
    pub path_fraction: f32,
    /// Deterministic physics state digest at the end of the run.
    pub digest: u64,
}

fn spawn_box(app: &mut App, body: RigidBody, half: Vec3, pos: Vec3, angular_velocity: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(pos),
            body,
            Collider {
                shape: ColliderShape::Box { half_extents: half },
                ..Collider::default()
            },
            Velocity {
                linear: Vec3::ZERO,
                angular: angular_velocity,
            },
        ))
        .id()
}

/// Builds the headless mechanical-joints sample app and spawns all four mechanisms.
pub fn build_mechanisms_app() -> (App, MechanismsEntities) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);

    // 1. Meshed gear train (10 teeth driving 30 teeth => ratio = 3.0, w_wheel = -w_pinion / 3).
    let gear_pinion = spawn_box(
        &mut app,
        RigidBody::dynamic(),
        Vec3::splat(0.35),
        Vec3::new(-6.0, 4.0, 0.0),
        Vec3::new(0.0, 0.0, 6.0),
    );
    let gear_wheel = spawn_box(
        &mut app,
        RigidBody::dynamic(),
        Vec3::splat(0.55),
        Vec3::new(-4.0, 4.0, 0.0),
        Vec3::ZERO,
    );
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(-6.0, 4.0, 0.0)),
        RigidBody::static_body(),
        Joint {
            kind: JointKind::Revolute {
                axis: Vec3::Z,
                limits: None,
                motor: None,
            },
            connected: gear_pinion,
            ..Joint::default()
        },
        JointNoContacts,
    ));
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(-4.0, 4.0, 0.0)),
        RigidBody::static_body(),
        Joint {
            kind: JointKind::Revolute {
                axis: Vec3::Z,
                limits: None,
                motor: None,
            },
            connected: gear_wheel,
            ..Joint::default()
        },
        JointNoContacts,
    ));
    app.world_mut().entity_mut(gear_pinion).insert((
        Joint {
            kind: JointKind::Gear {
                axis_a: Vec3::Z,
                axis_b: Vec3::Z,
                ratio: 3.0,
            },
            connected: gear_wheel,
            ..Joint::default()
        },
        JointNoContacts,
    ));

    // 2. Rack-and-pinion steering/lift mechanism (ratio = 2.0 rad/m).
    let rack_pinion = spawn_box(
        &mut app,
        RigidBody::dynamic(),
        Vec3::splat(0.35),
        Vec3::new(0.0, 5.0, 0.0),
        Vec3::new(0.0, 0.0, 4.0),
    );
    let rack_bar = spawn_box(
        &mut app,
        RigidBody::dynamic(),
        Vec3::new(1.5, 0.2, 0.2),
        Vec3::new(0.0, 3.5, 0.0),
        Vec3::ZERO,
    );
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
        RigidBody::static_body(),
        Joint {
            kind: JointKind::Revolute {
                axis: Vec3::Z,
                limits: None,
                motor: None,
            },
            connected: rack_pinion,
            ..Joint::default()
        },
        JointNoContacts,
    ));
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 3.5, 0.0)),
        RigidBody::static_body(),
        Joint {
            kind: JointKind::Prismatic {
                axis: Vec3::X,
                limits: None,
                motor: None,
            },
            connected: rack_bar,
            ..Joint::default()
        },
        JointNoContacts,
    ));
    app.world_mut().entity_mut(rack_pinion).insert((
        Joint {
            kind: JointKind::RackAndPinion {
                hinge_axis: Vec3::Z,
                slider_axis: Vec3::X,
                ratio: 2.0,
            },
            connected: rack_bar,
            ..Joint::default()
        },
        JointNoContacts,
    ));

    // 3. 2:1 mechanical advantage pulley lifting an equal-mass load.
    let pulley_counterweight = spawn_box(
        &mut app,
        RigidBody::dynamic(),
        Vec3::splat(0.3),
        Vec3::new(4.0, 6.0, 0.0),
        Vec3::ZERO,
    );
    let pulley_load = spawn_box(
        &mut app,
        RigidBody::dynamic(),
        Vec3::splat(0.3),
        Vec3::new(6.0, 6.0, 0.0),
        Vec3::ZERO,
    );
    app.world_mut().entity_mut(pulley_counterweight).insert((
        Joint {
            kind: JointKind::Pulley {
                fixed_point_a: Vec3::new(4.0, 10.0, 0.0),
                fixed_point_b: Vec3::new(6.0, 10.0, 0.0),
                ratio: 2.0,
                min_length: 0.0,
                max_length: -1.0,
            },
            connected: pulley_load,
            ..Joint::default()
        },
        JointNoContacts,
    ));

    // 4. Motorized cart riding along a 3D cubic Hermite track.
    let path_cart = spawn_box(
        &mut app,
        RigidBody::dynamic(),
        Vec3::splat(0.3),
        Vec3::new(0.0, 1.0, 6.0),
        Vec3::ZERO,
    );
    let path_track = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 6.0)),
            RigidBody::static_body(),
            Joint {
                kind: JointKind::Path {
                    points: PathControlPoint::catmull_rom(
                        &[
                            Vec3::new(0.0, 0.0, 0.0),
                            Vec3::new(2.0, 1.0, 1.0),
                            Vec3::new(4.0, 0.5, 3.0),
                            Vec3::new(6.0, 0.0, 3.0),
                        ],
                        Vec3::Y,
                        false,
                    ),
                    looped: false,
                    rotation_mode: PathRotationMode::ToPath,
                    motor_mode: PathMotorMode::Velocity,
                    motor_target: 2.5,
                    motor_stiffness: 4.0,
                    motor_damping: 1.0,
                    max_force: 160.0,
                    max_friction: 0.0,
                },
                connected: path_cart,
                ..Joint::default()
            },
            JointNoContacts,
        ))
        .id();

    (
        app,
        MechanismsEntities {
            gear_pinion,
            gear_wheel,
            rack_pinion,
            rack_bar,
            pulley_counterweight,
            pulley_load,
            path_track,
            path_cart,
        },
    )
}

fn entity_pos(app: &App, entity: Entity) -> Vec3 {
    if let Some(p) = app.world().get::<PhysicsPose>(entity) {
        return p.translation;
    }
    app.world()
        .get::<Transform>(entity)
        .map_or(Vec3::ZERO, |t| t.translation)
}

/// Runs the mechanical joints sample deterministically for `config.steps` fixed steps.
#[must_use]
pub fn run_mechanisms(config: &MechanismsConfig) -> MechanismsReport {
    let (mut app, ids) = build_mechanisms_app();
    for _ in 0..config.steps {
        app.update();
    }
    let gear_pinion_omega = app
        .world()
        .get::<Velocity>(ids.gear_pinion)
        .map_or(0.0, |v| v.angular.z);
    let gear_wheel_omega = app
        .world()
        .get::<Velocity>(ids.gear_wheel)
        .map_or(0.0, |v| v.angular.z);
    let rack_travel_x = entity_pos(&app, ids.rack_bar).x;
    let pulley_load_lift_y = entity_pos(&app, ids.pulley_load).y - 6.0;
    let path_fraction = app
        .world()
        .resource::<PhysicsWorld>()
        .path_joint_fraction(ids.path_track)
        .unwrap_or(0.0);
    let digest = app.world().resource::<PhysicsWorld>().state_digest();
    MechanismsReport {
        gear_pinion_omega,
        gear_wheel_omega,
        rack_travel_x,
        pulley_load_lift_y,
        path_fraction,
        digest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mechanisms_sample_exercises_all_four_joints_deterministically() {
        let cfg = MechanismsConfig::default();
        let r1 = run_mechanisms(&cfg);
        assert!(
            r1.gear_pinion_omega.abs() > 0.2
                && (r1.gear_pinion_omega + 3.0 * r1.gear_wheel_omega).abs() < 0.08,
            "gear train ratio 3:1 failed: {r1:?}"
        );
        assert!(r1.rack_travel_x > 0.3, "rack did not advance: {r1:?}");
        assert!(
            r1.pulley_load_lift_y > 0.4,
            "2:1 pulley did not lift load: {r1:?}"
        );
        assert!(r1.path_fraction > 0.5, "path cart did not advance: {r1:?}");

        let r2 = run_mechanisms(&cfg);
        assert_eq!(r1.digest, r2.digest, "mechanisms sample must be deterministic");
    }
}
