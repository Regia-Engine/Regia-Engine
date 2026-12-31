// SPDX-License-Identifier: MPL-2.0
//! Fixed-step boat stability on a moving lake through the live buoyancy bridge.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_framework::buoyancy::BuoyancyPlugin;
use regia_physics::{Collider, ColliderShape, Mass, PhysicsPlugin, PhysicsPose, RigidBody};
use regia_scene::Transform;
use regia_terrain::WaterPlugin;
use regia_terrain::water_body::{Floater, FloaterState, Swell, WaterBody, WaterClock, WaterLook};

fn ride() -> [f32; 3] {
    let mut app = App::new();
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )))
    .insert_resource(fixed)
    .add_plugins((PhysicsPlugin, WaterPlugin, BuoyancyPlugin));
    let mut lake = WaterBody::plane([0.0; 3], [60.0; 2], WaterLook::lake());
    lake.swell = Some(Swell::open_sea([1.0, 0.4], 0.45, 20.0, 4));
    app.world_mut().spawn(lake.clone());
    let half = Vec3::new(1.8, 0.3, 0.9);
    let mut boat = Floater::box_points(half.to_array(), [4, 1, 2]);
    let mass = 500.0 * boat.volume();
    boat.linear_drag = 2.0 * mass;
    boat.angular_drag = mass;
    let inertia = (Vec3::splat(half.length_squared()) - half * half) * (mass / 3.0);
    let entity = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.25, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box { half_extents: half },
                ..Collider::default()
            },
            Mass::Explicit {
                mass,
                center_of_mass: Vec3::ZERO,
                principal_inertia: inertia,
            },
            boat,
        ))
        .id();
    let mut peak = [0.0_f32; 3];
    for step in 0..720 {
        app.update();
        if step < 120 {
            continue;
        }
        let world = app.world();
        let clock = world.resource::<WaterClock>();
        let pose = world.get::<PhysicsPose>(entity).expect("boat stepped");
        let state = world.get::<FloaterState>(entity).expect("water force");
        assert_eq!(state.tick, clock.tick);
        assert!(state.forces.wet_points > 0, "dry at {step}");
        let p = pose.translation;
        let h = lake.surface(p.x, p.z, clock).expect("over lake").height;
        let tilt = (pose.rotation * Vec3::Y).angle_between(Vec3::Y);
        let drift = p.with_y(0.0).length();
        let errors = [(p.y - h).abs(), tilt, drift];
        for (max, error) in peak.iter_mut().zip(errors) {
            assert!(error.is_finite(), "step {step}: {errors:?}");
            *max = max.max(error);
        }
    }
    peak
}

#[test]
fn boat_lab_stays_upright_and_replays() {
    let peak = ride();
    eprintln!("boat lab over 600 steps: peak heave error (m), tilt (rad), drift (m) = {peak:?}");
    assert!(peak[0] < 0.25 && peak[1] < 0.4 && peak[2] < 3.0, "{peak:?}");
    assert_eq!(peak.map(f32::to_bits), ride().map(f32::to_bits));
    // Keep the single-sample envelope, rounded outward to millimeters and milliradians.
    for (measured, limit) in peak.into_iter().zip([0.081, 0.132, 0.526]) {
        assert!(
            measured <= limit,
            "boat peak {measured} exceeds {limit}: {peak:?}"
        );
    }
}
