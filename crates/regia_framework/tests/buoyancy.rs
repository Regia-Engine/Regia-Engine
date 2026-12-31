// SPDX-License-Identifier: MPL-2.0
//! Floating bodies with rapier (spec 87 § 5.2, ADR-1828): a sphere of half the water's density
//! settles with its center on the level, a floater in a stream drifts downstream, and two runs
//! of the same steps end bit-identical.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_framework::buoyancy::BuoyancyPlugin;
use regia_physics::{
    Collider, ColliderShape, ExternalForce, Mass, PhysicsPlugin, PhysicsPose, PhysicsWorld, RigidBody,
    Velocity,
};
use regia_scene::Transform;
use regia_scene::weather::ObjectWetness;
use regia_terrain::WaterSettings;
use regia_terrain::water_body::float::{
    FRESH_WATER_DENSITY, Floater, FloaterState, SEA_WATER_DENSITY, sphere_volume,
};
use regia_terrain::water_body::{
    ContactRippleField, HullFloater, HullFloaterState, HullMesh, RibbonPoint, WakeField, WakeTrail,
    WaterBody, WaterLook,
};

const RADIUS: f32 = 0.5;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed)
        .add_plugins((PhysicsPlugin, BuoyancyPlugin));
    app
}

fn spawn_ball(app: &mut App, at: Vec3, drag: f32) -> Entity {
    let mass = 0.5 * FRESH_WATER_DENSITY * sphere_volume(RADIUS);
    let inertia = 0.4 * mass * RADIUS * RADIUS;
    let mut floater = Floater::sphere(RADIUS);
    floater.linear_drag = drag;
    floater.angular_drag = 50.0;
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: RADIUS },
                ..Collider::default()
            },
            Mass::Explicit {
                mass,
                center_of_mass: Vec3::ZERO,
                principal_inertia: Vec3::splat(inertia),
            },
            floater,
        ))
        .id()
}

fn pose(app: &App, ball: Entity) -> Vec3 {
    app.world()
        .get::<PhysicsPose>(ball)
        .map(|p| p.translation)
        .expect("the ball has been stepped")
}

/// Linear and angular speed the solver stored on the body after the step.
///
/// `Velocity` is written back only when the entity already has that component, so a
/// missing component is not a speed. This reads the physics world directly.
fn solver_speeds(app: &App, entity: Entity) -> (f32, f32) {
    let physics = app.world().resource::<PhysicsWorld>();
    let body = regia_physics::pd::body_dynamics(physics, entity)
        .expect("the body is in the physics world after the step");
    (body.linear.length(), body.angular.length())
}

/// Drops the ball onto a lake at y = 2 and runs 10 s; returns the final pose and state.
fn settle() -> (Vec3, FloaterState) {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()));
    let ball = spawn_ball(&mut app, Vec3::new(3.0, 3.5, -1.0), 1500.0);
    for _ in 0..600 {
        app.update();
    }
    let state = *app.world().get::<FloaterState>(ball).expect("floater state");
    (pose(&app, ball), state)
}

#[test]
fn half_density_ball_floats_on_the_level() {
    let (at, state) = settle();
    assert!((at.y - 2.0).abs() < 0.01, "center at {at}");
    assert!(
        (at.x - 3.0).abs() < 1.0e-3 && (at.z + 1.0).abs() < 1.0e-3,
        "no drift on still water: {at}"
    );
    assert!((state.forces.submerged_fraction - 0.5).abs() < 0.02, "{state:?}");
    assert_eq!(state.forces.wet_points, 1);
}

#[test]
fn same_steps_same_bits() {
    let (a, sa) = settle();
    let (b, sb) = settle();
    assert_eq!(a.to_array().map(f32::to_bits), b.to_array().map(f32::to_bits));
    assert_eq!(sa, sb);
}

/// After the draft is reached, two more seconds of still water do not walk the body.
/// The span is the rest jitter: vertical, horizontal, and the speed the solver writes back.
#[test]
fn a_settled_ball_does_not_jitter() {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()));
    let ball = spawn_ball(&mut app, Vec3::new(3.0, 3.5, -1.0), 1500.0);
    for _ in 0..600 {
        app.update();
    }
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut max_speed = 0.0f32;
    let mut max_spin = 0.0f32;
    let mut max_drift = 0.0f32;
    for _ in 0..120 {
        app.update();
        let at = pose(&app, ball);
        min_y = min_y.min(at.y);
        max_y = max_y.max(at.y);
        max_drift = max_drift.max((at.x - 3.0).abs()).max((at.z + 1.0).abs());
        let (speed, spin) = solver_speeds(&app, ball);
        max_speed = max_speed.max(speed);
        max_spin = max_spin.max(spin);
    }
    assert!(
        max_y - min_y < 1.0e-3,
        "vertical rest span {} ({}..{})",
        max_y - min_y,
        min_y,
        max_y
    );
    assert!(max_drift < 1.0e-3, "horizontal drift {max_drift}");
    assert!(max_speed < 1.0e-2, "speed at rest {max_speed}");
    assert!(max_spin < 1.0e-2, "spin at rest {max_spin}");
    assert!(
        (0.5 * (min_y + max_y) - 2.0).abs() < 0.01,
        "draft {min_y}..{max_y}"
    );
}

fn tilt_rad(app: &App, entity: Entity) -> f32 {
    let w = app
        .world()
        .get::<PhysicsPose>(entity)
        .expect("pose")
        .rotation
        .w
        .abs()
        .min(1.0);
    2.0 * w.acos()
}

/// Box inertia about the origin, `m/12 · (b² + c²)` on each axis.
fn box_inertia(mass: f32, half: [f32; 3]) -> Vec3 {
    let full = [2.0 * half[0], 2.0 * half[1], 2.0 * half[2]];
    Vec3::new(
        mass / 12.0 * (full[1] * full[1] + full[2] * full[2]),
        mass / 12.0 * (full[0] * full[0] + full[2] * full[2]),
        mass / 12.0 * (full[0] * full[0] + full[1] * full[1]),
    )
}

/// Spawns a dynamic box floater on the caller’s lake and returns its entity.
fn spawn_box(
    app: &mut App,
    half: [f32; 3],
    counts: [u32; 3],
    density: f32,
    at: Vec3,
    rotation: Quat,
    angular_drag: f32,
) -> Entity {
    let mass = density * 8.0 * half[0] * half[1] * half[2];
    let mut floater = Floater::box_points(half, counts);
    floater.linear_drag = 4000.0;
    floater.angular_drag = angular_drag;
    app.world_mut()
        .spawn((
            Transform {
                translation: at,
                rotation,
                scale: Vec3::ONE,
            },
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::from_array(half),
                },
                ..Collider::default()
            },
            Mass::Explicit {
                mass,
                center_of_mass: Vec3::ZERO,
                principal_inertia: box_inertia(mass, half),
            },
            floater,
        ))
        .id()
}

/// Steps `settle` times, then one second, and returns the final pose, the vertical span,
/// the peak solver speed, the peak spin and the peak tilt over that second.
fn sample_rest(app: &mut App, body: Entity, settle: usize) -> (Vec3, f32, f32, f32, f32) {
    for _ in 0..settle {
        app.update();
    }
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut max_speed = 0.0f32;
    let mut max_spin = 0.0f32;
    let mut max_tilt = 0.0f32;
    for _ in 0..60 {
        app.update();
        let y = pose(app, body).y;
        min_y = min_y.min(y);
        max_y = max_y.max(y);
        let (speed, spin) = solver_speeds(app, body);
        max_speed = max_speed.max(speed);
        max_spin = max_spin.max(spin);
        max_tilt = max_tilt.max(tilt_rad(app, body));
    }
    (pose(app, body), max_y - min_y, max_speed, max_spin, max_tilt)
}

fn lake_app() -> App {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()));
    app
}

/// Center height on a lake at y = 2 for a body of `height` whose draft is `density / ρ · height`.
fn archimedes_y(half_height: f32, height: f32, density: f32) -> f32 {
    let draft = density / FRESH_WATER_DENSITY * height;
    2.0 - half_height + (height - draft)
}

fn assert_still(density: f32, at: Vec3, span: f32, speed: f32, spin: f32, tilt: f32, expect_y: f32) {
    assert!(
        (at.y - expect_y).abs() < 0.05,
        "density {density}: center {at} vs {expect_y} span {span} speed {speed} spin {spin} tilt {tilt}"
    );
    assert!(
        span < 1.0e-3,
        "density {density}: rest span {span} at {at} spin {spin} tilt {tilt}"
    );
    assert!(speed < 1.0e-2, "density {density}: speed at rest {speed} at {at}");
    assert!(
        spin < 1.0e-2,
        "density {density}: spin at rest {spin} tilt {tilt} speed {speed} at {at}"
    );
}

/// A flat hull is wider than it is tall, so a small roll produces a restoring moment.
/// Densities 300, 500 and 800 settle within 5 cm of the Archimedes draft and then hold
/// still: vertical span under 1 mm, solver speed under 1 cm/s, spin under 0.01 rad/s,
/// and no horizontal walk.
#[test]
fn a_stable_hull_settles_at_the_archimedes_draft_without_jitter() {
    let half = [1.0_f32, 0.25, 1.0];
    let height = 2.0 * half[1];
    for density in [300.0, 500.0, 800.0] {
        let mut app = lake_app();
        let body = spawn_box(
            &mut app,
            half,
            [4, 2, 4],
            density,
            Vec3::new(0.0, 2.2, 0.0),
            Quat::IDENTITY,
            200.0,
        );
        let (at, span, speed, spin, tilt) = sample_rest(&mut app, body, 900);
        let expect_y = archimedes_y(half[1], height, density);
        assert_still(density, at, span, speed, spin, tilt, expect_y);
        assert!(
            at.x.abs() < 0.02 && at.z.abs() < 0.02,
            "density {density}: no drift {at} tilt {tilt}"
        );
    }
}

/// The same 1 m cube at density 800 has a restoring moment and stays face-up at its draft.
#[test]
fn a_heavy_cube_stays_upright_at_its_draft() {
    let half = [0.5_f32; 3];
    let mut app = lake_app();
    let body = spawn_box(
        &mut app,
        half,
        [4, 4, 4],
        800.0,
        Vec3::new(0.0, 2.2, 0.0),
        Quat::IDENTITY,
        200.0,
    );
    let (at, span, speed, spin, tilt) = sample_rest(&mut app, body, 1_200);
    assert_still(
        800.0,
        at,
        span,
        speed,
        spin,
        tilt,
        archimedes_y(half[1], 1.0, 800.0),
    );
    assert!(at.x.abs() < 0.02 && at.z.abs() < 0.02, "no drift: {at}");
    assert!(tilt < 0.05, "stayed upright: tilt {tilt} at {at}");
}

/// A 1 m cube of spheres at density 300 or 500 has a capsizing moment at the face-up draft.
/// Seeded one degree off upright, it rolls to a still attitude: the center stays within
/// 5 cm of the face-up Archimedes height, the roll carries it sideways, and the following
/// second does not jitter. The upright pose is unstable, but a perfectly symmetric drop
/// can sit on it, so the roll is seeded instead of waiting on roundoff.
#[test]
fn an_unstable_cube_rolls_and_then_rests() {
    let half = [0.5_f32; 3];
    let seeded = Quat::from_rotation_x(1.0_f32.to_radians());
    for density in [300.0, 500.0] {
        let mut app = lake_app();
        let body = spawn_box(
            &mut app,
            half,
            [4, 4, 4],
            density,
            Vec3::new(0.0, 2.2, 0.0),
            seeded,
            200.0,
        );
        let (at, span, speed, spin, tilt) = sample_rest(&mut app, body, 1_800);
        assert_still(
            density,
            at,
            span,
            speed,
            spin,
            tilt,
            archimedes_y(half[1], 1.0, density),
        );
        let horiz = at.x.hypot(at.z);
        assert!(
            (0.05..0.5).contains(&horiz),
            "density {density}: roll shifts the center, horiz {horiz} at {at} tilt {tilt}"
        );
        assert!(
            (0.4..1.2).contains(&tilt),
            "density {density}: edge-down rest tilt {tilt} at {at}"
        );
    }
}

/// A flat hull rolled 15 degrees about Z rights itself through the solver (spec 87 § 5.2).
#[test]
fn a_tilted_box_rights_itself() {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()));
    let body = spawn_box(
        &mut app,
        [1.0, 0.25, 1.0],
        [4, 2, 4],
        500.0,
        Vec3::new(0.0, 2.4, 0.0),
        Quat::from_rotation_z(15.0_f32.to_radians()),
        800.0,
    );
    // This hull's righting moment removes most of a 15° roll in a fraction of a second.
    // Sample while the pose is still clearly rolled, then after the ring has died.
    for _ in 0..10 {
        app.update();
    }
    let early = tilt_rad(&app, body);
    for _ in 0..590 {
        app.update();
    }
    let late = tilt_rad(&app, body);
    let (_speed, spin) = solver_speeds(&app, body);
    let at = pose(&app, body);
    assert!(early > 0.12, "the rolled pose reached the solver: {early}");
    assert!(late < early * 0.5, "righted {early} -> {late}");
    assert!(late < 0.02, "settled upright: {late} from {early}");
    assert!(spin < 0.01, "spin after righting {spin} tilt {late}");
    assert!((at.y - 2.0).abs() < 0.05, "draft after righting {at}");
    assert!(
        at.x.abs() < 0.05 && at.z.abs() < 0.02,
        "no walk while righting {at}"
    );
}

/// Spec 87 § 5.2: the bridge writes `ExternalForce` only while the body is in the water and
/// removes the force it wrote when the body leaves it (here: the lake is despawned).
#[test]
fn the_force_is_removed_when_the_body_leaves_the_water() {
    let mut app = app();
    let lake = app
        .world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()))
        .id();
    let ball = spawn_ball(&mut app, Vec3::new(0.0, 8.0, 0.0), 1500.0);
    for _ in 0..5 {
        app.update();
    }
    assert!(
        app.world().get::<ExternalForce>(ball).is_none(),
        "a falling, dry ball gets no force from the bridge"
    );
    for _ in 0..600 {
        app.update();
    }
    let wet = app
        .world()
        .get::<ExternalForce>(ball)
        .cloned()
        .expect("afloat: the bridge writes the force");
    assert!(wet.force.y > 0.0, "{wet:?}");
    app.world_mut().despawn(lake);
    app.update();
    assert!(
        app.world().get::<ExternalForce>(ball).is_none(),
        "out of the water: the bridge removed its force"
    );
    let state = *app.world().get::<FloaterState>(ball).expect("floater state");
    assert_eq!(state.forces.wet_points, 0, "{state:?}");
    let before = pose(&app, ball).y;
    for _ in 0..30 {
        app.update();
    }
    // Half a second of free fall drops about 1.2 m; no stale buoyancy holds it up.
    assert!(
        pose(&app, ball).y < before - 0.8,
        "{} -> {}",
        before,
        pose(&app, ball).y
    );
}

/// A force a host puts on a floater that stays dry is not the bridge's: it is left alone.
#[test]
fn a_host_force_on_a_dry_floater_is_kept() {
    let mut app = app();
    let ball = spawn_ball(&mut app, Vec3::new(0.0, 4.0, 0.0), 0.0);
    let host = ExternalForce {
        force: Vec3::new(0.0, 1.0, 0.0),
        torque: Vec3::ZERO,
    };
    app.world_mut().entity_mut(ball).insert(host.clone());
    for _ in 0..10 {
        app.update();
    }
    assert_eq!(app.world().get::<ExternalForce>(ball), Some(&host));
}

#[test]
fn stream_carries_a_floater_downstream() {
    let mut app = app();
    let points = (0..2)
        .map(|i| RibbonPoint {
            position: [-20.0 + 60.0 * i as f32, 0.0, 0.0],
            width: 8.0,
            depth: 1.5,
            speed: Some(1.2),
        })
        .collect();
    app.world_mut()
        .spawn(WaterBody::ribbon(points, WaterLook::clear_stream()));
    let ball = spawn_ball(&mut app, Vec3::new(0.0, 0.0, 0.0), 600.0);
    for _ in 0..300 {
        app.update();
    }
    let at = pose(&app, ball);
    // Five seconds at up to 1.2 m/s: well downstream, still near the centerline and afloat.
    assert!(at.x > 2.0 && at.x < 6.5, "{at}");
    assert!(at.z.abs() < 0.5, "{at}");
    assert!(at.y.abs() < 0.2, "{at}");
}

#[test]
fn outline_lake_buoyancy_and_raycast_match_concave_outline_and_hole() {
    // Concave L-shaped lake at y = 2.0 with an island hole in its lower-left quadrant.
    let outer = vec![
        [0.0, 0.0],
        [20.0, 0.0],
        [20.0, 10.0],
        [10.0, 10.0],
        [10.0, 20.0],
        [0.0, 20.0],
    ];
    let island = vec![[2.0, 2.0], [8.0, 2.0], [8.0, 8.0], [2.0, 8.0]];
    let lake = WaterBody::outline_with_holes(2.0, outer, vec![island], WaterLook::lake());

    let mut app = app();
    app.world_mut().spawn(lake.clone());

    // Wet arm floats; concave bay (inside AABB, outside outline) and island hole fall dry.
    let wet_ball = spawn_ball(&mut app, Vec3::new(15.0, 3.0, 5.0), 1500.0);
    let bay_ball = spawn_ball(&mut app, Vec3::new(15.0, 3.0, 15.0), 1500.0);
    let island_ball = spawn_ball(&mut app, Vec3::new(5.0, 3.0, 5.0), 1500.0);

    for _ in 0..360 {
        app.update();
    }

    let wet_pos = pose(&app, wet_ball);
    let wet_state = *app
        .world()
        .get::<FloaterState>(wet_ball)
        .expect("wet floater state");
    assert!(
        (wet_pos.y - 2.0).abs() < 0.05,
        "wet ball should float at y=2: {wet_pos}"
    );
    assert_eq!(wet_state.forces.wet_points, 1);
    assert!(
        (wet_state.forces.submerged_fraction - 0.5).abs() < 0.05,
        "{wet_state:?}"
    );

    let bay_pos = pose(&app, bay_ball);
    let bay_state = *app
        .world()
        .get::<FloaterState>(bay_ball)
        .expect("bay floater state");
    assert_eq!(
        bay_state.forces.wet_points, 0,
        "concave bay must stay dry: {bay_state:?}"
    );
    assert!(
        bay_pos.y < -20.0,
        "bay ball must fall freely without buoyancy: {bay_pos}"
    );

    let island_pos = pose(&app, island_ball);
    let island_state = *app
        .world()
        .get::<FloaterState>(island_ball)
        .expect("island floater state");
    assert_eq!(
        island_state.forces.wet_points, 0,
        "island hole must stay dry: {island_state:?}"
    );
    assert!(
        island_pos.y < -20.0,
        "island ball must fall freely without buoyancy: {island_pos}"
    );
}

/// ADR-15176: a wet floater moving through the water injects wake patches into the `WakeField`, and
/// the bridge records the floater's `WakeTrail` so a later resting step stops injecting.
#[test]
fn a_moving_floater_leaves_a_wake() {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()));
    let ball = spawn_ball(&mut app, Vec3::new(0.0, 2.0, 0.0), 5.0);
    app.world_mut().entity_mut(ball).insert(Velocity {
        linear: Vec3::new(2.0, 0.0, 0.0),
        ..Velocity::default()
    });
    for _ in 0..30 {
        app.update();
    }
    let injected = app
        .world()
        .get_resource::<WakeField>()
        .map(|w| w.injected())
        .unwrap_or(0);
    assert!(
        injected > 0,
        "a moving floater leaves a wake: injected {injected}"
    );
    assert!(
        app.world().get::<WakeTrail>(ball).is_some(),
        "the bridge records the floater's trail"
    );
}

/// A wood box on a level lake gets an upward hull force. A body that also has a sphere
/// floater keeps the sphere path and gets no hull state (ADR-16500).
#[test]
fn a_hull_box_is_pushed_up_and_a_sphere_floater_keeps_the_sphere_path() {
    {
        let mut app = app();
        app.world_mut()
            .spawn(WaterBody::plane([0.0, 0.0, 0.0], [50.0, 50.0], WaterLook::lake()));
        let half = [0.2_f32, 0.1, 0.1];
        let hull = HullMesh::box_centered(half).expect("box");
        let mass = 500.0 * hull.volume();
        let mut floater = HullFloater::new(vec![hull]);
        floater.fluid_density = SEA_WATER_DENSITY;
        let wood = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::ZERO),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(half[0], half[1], half[2]),
                    },
                    ..Collider::default()
                },
                Mass::Explicit {
                    mass,
                    center_of_mass: Vec3::ZERO,
                    principal_inertia: Vec3::splat(0.05),
                },
                floater,
            ))
            .id();
        for _ in 0..8 {
            app.update();
        }
        let state = app
            .world()
            .get::<HullFloaterState>(wood)
            .copied()
            .expect("hull state");
        assert!(state.submerged_volume > 0.0, "{state:?}");
        assert!(state.force[1] > 0.0, "{state:?}");
        let ext = app.world().get::<ExternalForce>(wood).expect("water force");
        assert!(ext.force.y > 0.0, "{ext:?}");
    }

    {
        let mut app = app();
        app.world_mut()
            .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()));
        let ball = spawn_ball(&mut app, Vec3::new(0.0, 2.0, 0.0), 1500.0);
        let hull = HullMesh::box_centered([0.2, 0.1, 0.1]).expect("box");
        app.world_mut()
            .entity_mut(ball)
            .insert(HullFloater::new(vec![hull]));
        for _ in 0..8 {
            app.update();
        }
        assert!(
            app.world().get::<FloaterState>(ball).is_some(),
            "the sphere path still writes its state"
        );
        assert!(
            app.world().get::<HullFloaterState>(ball).is_none(),
            "a sphere floater does not take the hull path"
        );
    }
}

/// A hull moving along the waterline records a contact ripple and is still pushed up (ADR-16548).
/// The ripple is not part of the force.
#[test]
fn a_moving_hull_leaves_a_contact_ripple_and_is_still_pushed_up() {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 0.0, 0.0], [50.0, 50.0], WaterLook::lake()));
    let half = [0.2_f32, 0.1, 0.1];
    let hull = HullMesh::box_centered(half).expect("box");
    let mass = 500.0 * hull.volume();
    let mut floater = HullFloater::new(vec![hull]);
    floater.fluid_density = SEA_WATER_DENSITY;
    let wood = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::ZERO),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(half[0], half[1], half[2]),
                },
                ..Collider::default()
            },
            Mass::Explicit {
                mass,
                center_of_mass: Vec3::ZERO,
                principal_inertia: Vec3::splat(0.05),
            },
            floater,
            Velocity {
                linear: Vec3::new(2.0, 0.0, 0.0),
                ..Velocity::default()
            },
        ))
        .id();
    for _ in 0..8 {
        app.update();
    }
    let state = app
        .world()
        .get::<HullFloaterState>(wood)
        .copied()
        .expect("hull state");
    assert!(state.force[1] > 0.0, "{state:?}");
    let live = app.world().resource::<ContactRippleField>().len();
    assert!(live > 0, "a crossing hull leaves a contact ripple, live {live}");
}

#[test]
fn shore_swell_multipoint_floater_wake_lifecycle() {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()));
    let mass = FRESH_WATER_DENSITY * sphere_volume(0.5);
    let raft = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(3.0, 0.4, 0.4),
                },
                ..Collider::default()
            },
            Mass::Explicit {
                mass,
                center_of_mass: Vec3::ZERO,
                principal_inertia: Vec3::splat(mass * 3.0),
            },
            Floater {
                points: vec![
                    regia_terrain::water_body::FloatPoint {
                        offset: [-3.0, 0.0, 0.0],
                        radius: 0.5,
                    },
                    regia_terrain::water_body::FloatPoint {
                        offset: [3.0, 0.0, 0.0],
                        radius: 0.5,
                    },
                ],
                fluid_density: FRESH_WATER_DENSITY,
                linear_drag: 0.0,
                angular_drag: 0.0,
            },
            Velocity {
                linear: Vec3::ZERO,
                angular: Vec3::new(0.0, 1.5, 0.0),
            },
        ))
        .id();
    for _ in 0..20 {
        app.update();
    }
    let injected_spinning = app
        .world()
        .get_resource::<WakeField>()
        .map_or(0, WakeField::injected);
    assert!(
        injected_spinning >= 2,
        "a spinning multipoint floater with zero linear velocity must inject wakes from its moving pontoons: injected={injected_spinning}"
    );
    // Stop the raft: resting fixed steps must stop injecting and decay to zero.
    app.world_mut().entity_mut(raft).insert(Velocity::default());
    for _ in 0..10 {
        app.update();
    }
    let after_settle = app
        .world()
        .get_resource::<WakeField>()
        .map_or(0, WakeField::injected);
    for _ in 0..15 {
        app.update();
    }
    let after_rest = app
        .world()
        .get_resource::<WakeField>()
        .map_or(0, WakeField::injected);
    assert_eq!(
        after_rest, after_settle,
        "a resting floater must not inject further wake patches"
    );
}

/// A patch from the first moving sphere must not reach the other one a step early.
#[test]
fn shore_swell_neighboring_floaters_read_the_same_wake_history() {
    let mut app = app();
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0; 2], WaterLook::lake()));
    let balls = [-1.5, 1.5].map(|z| {
        let entity = spawn_ball(&mut app, Vec3::new(0.0, 2.0, z), 0.0);
        app.world_mut().entity_mut(entity).insert(Velocity {
            linear: Vec3::X * 3.0,
            angular: Vec3::ZERO,
        });
        entity
    });
    for _ in 0..8 {
        app.update();
        let history = app.world().resource::<WakeField>();
        if history.injected() != 0 {
            assert_eq!(history.injected(), 2);
            let [left, right] = balls.map(|ball| {
                let state = app.world().get::<FloaterState>(ball).expect("wet ball");
                assert_eq!(state.forces.wet_points, 1);
                state.forces.force[1]
            });
            assert!(left > 0.0);
            assert_eq!(left.to_bits(), right.to_bits(), "first lift: {left} vs {right}");
            return;
        }
    }
    panic!("neither moving sphere emitted a wake");
}

fn wetness(app: &App, entity: Entity) -> Option<f32> {
    app.world().get::<ObjectWetness>(entity).map(|w| w.0)
}

fn lake(app: &mut App) -> Entity {
    app.world_mut()
        .spawn(WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake()))
        .id()
}

/// A floater comes out of the water as wet as it was deep and dries by the half-life.
#[test]
fn a_floater_stays_wet_after_the_water_and_dries_by_the_half_life() {
    let mut app = app();
    app.insert_resource(WaterSettings {
        dry_half_life_s: 1.0,
        ..WaterSettings::default()
    });
    let water = lake(&mut app);
    let ball = spawn_ball(&mut app, Vec3::new(0.0, 8.0, 0.0), 1500.0);
    // The physics step makes the body, so the bridges see it from the second step on.
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(wetness(&app, ball), Some(0.0), "above the water it is dry");
    for _ in 0..600 {
        app.update();
    }
    let floating = wetness(&app, ball).expect("wetness");
    let fraction = app
        .world()
        .get::<FloaterState>(ball)
        .expect("state")
        .forces
        .submerged_fraction;
    assert!(fraction > 0.3, "{fraction}");
    assert!(floating >= fraction && floating <= 1.0, "{floating} {fraction}");

    app.world_mut().despawn(water);
    for _ in 0..60 {
        app.update();
    }
    let after = wetness(&app, ball).expect("wetness");
    assert!((after / floating - 0.5).abs() < 1.0e-3, "{floating} -> {after}");
    for _ in 0..360 {
        app.update();
    }
    assert_eq!(wetness(&app, ball), Some(0.0), "dry again");
}

/// Half-life 0: no component is added, a value a host left goes to 0, and the body moves through
/// the same bits as with the effect on.
#[test]
fn wetness_off_adds_nothing_and_never_changes_the_motion() {
    let run = |half_life: f32| {
        let mut app = app();
        app.insert_resource(WaterSettings {
            dry_half_life_s: half_life,
            ..WaterSettings::default()
        });
        lake(&mut app);
        let ball = spawn_ball(&mut app, Vec3::new(3.0, 3.5, -1.0), 1500.0);
        let host = app.world_mut().spawn(ObjectWetness(1.0)).id();
        for _ in 0..300 {
            app.update();
        }
        let bits = pose(&app, ball).to_array().map(f32::to_bits);
        (bits, wetness(&app, ball), wetness(&app, host))
    };
    let (on_bits, on_wet, on_host) = run(4.5);
    let (off_bits, off_wet, off_host) = run(0.0);
    assert_eq!(on_bits, off_bits);
    assert!(on_wet.is_some_and(|w| w > 0.3), "{on_wet:?}");
    assert_eq!(off_wet, None);
    assert!(
        on_host.is_some_and(|w| w > 0.4 && w < 0.5),
        "5 s of 4.5: {on_host:?}"
    );
    assert_eq!(off_host, Some(0.0));
}

/// The bridges skip a kinematic body (a remote body on a client), but it still gets wet, from
/// either floater kind, and no force is written to it. A static body stays dry.
#[test]
fn a_kinematic_floater_gets_wet_without_a_force() {
    let mut app = app();
    lake(&mut app);
    let hull = HullMesh::box_centered([0.5; 3]).expect("box");
    let mut bodies = Vec::new();
    for (x, body) in [(0.0, RigidBody::kinematic()), (6.0, RigidBody::static_body())] {
        let at = Transform::from_translation(Vec3::new(x, 0.0, 0.0));
        let beside = Transform::from_translation(Vec3::new(x, 0.0, 6.0));
        let shape = Collider::default();
        let sphere = (at, body.clone(), shape.clone(), Floater::sphere(RADIUS));
        let boxed = (beside, body, shape, HullFloater::new(vec![hull.clone()]));
        bodies.push((
            app.world_mut().spawn(sphere).id(),
            app.world_mut().spawn(boxed).id(),
        ));
    }
    for _ in 0..3 {
        app.update();
    }
    for entity in [bodies[0].0, bodies[0].1] {
        assert!(
            wetness(&app, entity).is_some_and(|w| w > 0.99),
            "{:?}",
            wetness(&app, entity)
        );
        assert!(app.world().get::<ExternalForce>(entity).is_none());
    }
    for entity in [bodies[1].0, bodies[1].1] {
        assert_eq!(wetness(&app, entity), Some(0.0));
    }
}
