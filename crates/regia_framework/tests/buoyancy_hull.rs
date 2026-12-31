// SPDX-License-Identifier: MPL-2.0
//! Exact hull buoyancy through the physics bridge (spec 87 § 5.3, ADR-16720): a box and a V-shaped
//! hull dropped at a tilt come to rest upright at their analytic draft, two runs of the same steps
//! end bit-identical, the hull is used in place of the spheres when a body has both, and the force
//! goes away with the water.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_framework::buoyancy::{BuoyancyPlugin, hull_floater};
use regia_physics::{Collider, ColliderShape, ExternalForce, Mass, PhysicsPlugin, PhysicsPose, RigidBody};
use regia_scene::Transform;
use regia_terrain::water_body::float::{Floater, FloaterState};
use regia_terrain::water_body::hull_float::{HullFloater, MAX_HULL_VERTICES};
use regia_terrain::water_body::{WaterBody, WaterLook};

/// Height of the lake.
const LEVEL: f32 = 2.0;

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

fn lake() -> WaterBody {
    WaterBody::plane([0.0, LEVEL, 0.0], [50.0, 50.0], WaterLook::lake())
}

/// A body of `shape` with its exact floater, tilted 10° about z.
fn spawn(app: &mut App, shape: ColliderShape, mass: f32, center_of_mass: Vec3, inertia: Vec3) -> Entity {
    let mut hull = hull_floater(&shape).expect("the shape has a hull");
    assert_eq!(hull.validate(), Ok(()));
    hull.linear_drag = 5000.0;
    hull.angular_drag = 2000.0;
    app.world_mut()
        .spawn((
            Transform {
                rotation: Quat::from_rotation_z(10.0f32.to_radians()),
                ..Transform::from_translation(Vec3::new(3.0, LEVEL + 0.3, -1.0))
            },
            RigidBody::dynamic(),
            Collider {
                shape,
                ..Collider::default()
            },
            Mass::Explicit {
                mass,
                center_of_mass,
                principal_inertia: inertia,
            },
            hull,
        ))
        .id()
}

/// A 1 × 0.5 × 1 m box of density 600 kg/m³.
fn spawn_box(app: &mut App) -> Entity {
    let (mass, w, h) = (300.0f32, 1.0f32, 0.5f32);
    let side = mass * (w * w + h * h) / 12.0;
    spawn(
        app,
        ColliderShape::Box {
            half_extents: Vec3::new(0.5, 0.25, 0.5),
        },
        mass,
        Vec3::ZERO,
        Vec3::new(side, mass * w * w / 6.0, side),
    )
}

/// A keel-down triangular prism, 2 m wide at the deck, 0.5 m deep and 2 m long, of density
/// 490 kg/m³. Its origin is on the keel, so its center of mass is 1/3 m up.
fn spawn_prism(app: &mut App) -> Entity {
    let points = [-1.0f32, 1.0]
        .into_iter()
        .flat_map(|z| {
            [
                Vec3::new(0.0, 0.0, z),
                Vec3::new(-1.0, 0.5, z),
                Vec3::new(1.0, 0.5, z),
            ]
        })
        .collect();
    let mass = 490.0f32;
    // The section is an isosceles triangle of base b = 2 and height h = 0.5: its second moments per
    // area are b²/24 across and h²/18 up.
    let (across, up, along) = (4.0 / 24.0, 0.25 / 18.0, 4.0 / 12.0);
    spawn(
        app,
        ColliderShape::ConvexHull { points },
        mass,
        Vec3::new(0.0, 1.0 / 3.0, 0.0),
        mass * Vec3::new(up + along, across + along, across + up),
    )
}

/// Runs 20 s on the lake and returns the body's final pose and state.
fn settle(make: fn(&mut App) -> Entity) -> (Vec3, Quat, FloaterState) {
    let mut app = app();
    app.world_mut().spawn(lake());
    let body = make(&mut app);
    for _ in 0..1200 {
        app.update();
    }
    let pose = app.world().get::<PhysicsPose>(body).expect("stepped");
    let state = *app.world().get::<FloaterState>(body).expect("floater state");
    (pose.translation, pose.rotation, state)
}

fn tilt(rotation: Quat) -> f32 {
    (rotation * Vec3::Y).angle_between(Vec3::Y).to_degrees()
}

/// Draft of the box: `ρ_b / ρ · h` = 0.3 m.
#[test]
fn box_rests_at_its_analytic_draft() {
    let (at, rotation, state) = settle(spawn_box);
    let draft = LEVEL - (at.y - 0.25);
    assert!((draft - 0.3).abs() < 1.0e-3, "draft {draft}");
    assert!(tilt(rotation) < 0.1, "tilt {}", tilt(rotation));
    assert!((state.forces.submerged_volume - 0.3).abs() < 1.0e-3, "{state:?}");
    assert_eq!(state.forces.wet_points, 4, "{state:?}");
}

/// Draft of the prism: the wet section is similar to the whole, so `h · sqrt(ρ_b / ρ)` = 0.35 m.
#[test]
fn v_hull_rests_at_its_analytic_draft() {
    let (at, rotation, state) = settle(spawn_prism);
    let draft = LEVEL - at.y;
    assert!((draft - 0.35).abs() < 1.0e-3, "draft {draft}");
    assert!(tilt(rotation) < 0.1, "tilt {}", tilt(rotation));
    assert!((state.forces.submerged_volume - 0.49).abs() < 1.0e-3, "{state:?}");
    assert_eq!(state.forces.wet_points, 2, "{state:?}");
}

#[test]
fn same_steps_same_bits() {
    for make in [spawn_box as fn(&mut App) -> Entity, spawn_prism] {
        let (a, ra, sa) = settle(make);
        let (b, rb, sb) = settle(make);
        assert_eq!(a.to_array().map(f32::to_bits), b.to_array().map(f32::to_bits));
        assert_eq!(ra.to_array().map(f32::to_bits), rb.to_array().map(f32::to_bits));
        assert_eq!(sa, sb);
    }
}

/// With both components the hull carries the body, and taking the hull off goes back to the
/// spheres.
#[test]
fn the_hull_is_used_in_place_of_the_spheres() {
    let mut app = app();
    app.world_mut().spawn(lake());
    let body = spawn_box(&mut app);
    // One sphere under the middle: alone it would report one wet point.
    app.world_mut().entity_mut(body).insert(Floater::sphere(0.4));
    for _ in 0..600 {
        app.update();
    }
    let state = *app.world().get::<FloaterState>(body).expect("floater state");
    assert_eq!(state.forces.wet_points, 4, "{state:?}");
    assert!((state.forces.submerged_volume - 0.3).abs() < 5.0e-3, "{state:?}");
    app.world_mut().entity_mut(body).remove::<HullFloater>();
    app.update();
    let state = *app.world().get::<FloaterState>(body).expect("floater state");
    assert_eq!(state.forces.wet_points, 1, "{state:?}");
}

/// The bridge takes back the force it wrote when the water goes away.
#[test]
fn the_force_is_removed_with_the_water() {
    let mut app = app();
    let lake = app.world_mut().spawn(lake()).id();
    let body = spawn_box(&mut app);
    for _ in 0..120 {
        app.update();
    }
    let wet = app.world().get::<ExternalForce>(body).expect("afloat");
    assert!(wet.force.y > 0.0, "{wet:?}");
    app.world_mut().despawn(lake);
    app.update();
    assert!(app.world().get::<ExternalForce>(body).is_none());
    let state = app.world().get::<FloaterState>(body).expect("floater state");
    assert_eq!(state.forces.wet_points, 0, "{state:?}");
}

/// A point cloud over the vertex cap is thinned to a hull that still passes validation; shapes
/// without a hull give none.
#[test]
fn hull_floater_covers_boxes_and_point_clouds() {
    let n = 1000;
    let points = (0..n)
        .map(|i| {
            // Points spread evenly over the unit sphere.
            let y = 1.0 - 2.0 * (i as f32 + 0.5) / n as f32;
            let (sin, cos) = (i as f32 * 2.399_963_1).sin_cos();
            let r = (1.0 - y * y).sqrt();
            Vec3::new(r * cos, y, r * sin)
        })
        .collect();
    let ball = hull_floater(&ColliderShape::ConvexHull { points }).expect("a hull");
    assert!(ball.vertices.len() <= MAX_HULL_VERTICES);
    assert_eq!(ball.validate(), Ok(()));
    let sphere = 4.0 / 3.0 * std::f32::consts::PI;
    assert!(
        ball.volume() < sphere && ball.volume() > 0.95 * sphere,
        "{}",
        ball.volume()
    );
    assert!(hull_floater(&ColliderShape::Sphere { radius: 1.0 }).is_none());
    let flat = vec![Vec3::ZERO, Vec3::X, Vec3::Z, Vec3::new(1.0, 0.0, 1.0)];
    assert!(hull_floater(&ColliderShape::ConvexHull { points: flat }).is_none());
}
