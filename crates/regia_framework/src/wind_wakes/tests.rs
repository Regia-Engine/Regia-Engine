// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 5.5 / § 6.1 (ADR-11113): moving bodies blow automatic `Vehicle` wakes.

use std::f32::consts::PI;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_physics::{Collider, ColliderShape, RigidBody, ShapeAxis, Velocity};
use regia_scene::Transform;
use regia_scene::weather::SceneWind;
use regia_scene::wind_field::{
    WindAutoSources, WindField, WindFieldPlugin, WindSource, WindSourceInstance, WindSourceKind,
};

use super::{WindWake, WindWakePlugin, frontal_area};

fn close(a: f32, b: f32, tol: f32) -> bool {
    (a - b).abs() <= tol * b.abs().max(1.0)
}

/// The silhouettes are the shapes' exact projected areas.
#[test]
fn frontal_areas_are_silhouettes() {
    let r = 0.3;
    assert!(close(
        frontal_area(&ColliderShape::Sphere { radius: r }, Vec3::X),
        PI * r * r,
        1e-6
    ));
    let cap = ColliderShape::Capsule {
        half_height: 0.6,
        radius: r,
        axis: ShapeAxis::Y,
    };
    // Side on: the disc plus the 2r × 2h rectangle; end on: the disc.
    assert!(close(
        frontal_area(&cap, Vec3::X),
        PI * r * r + 2.0 * r * 1.2,
        1e-6
    ));
    assert!(close(frontal_area(&cap, Vec3::Y), PI * r * r, 1e-6));
    // A 4 × 1.5 × 2 m box: 1.5 × 2 m seen along X, 4 × 2 along Y, 4 × 1.5 along Z.
    let car = ColliderShape::Box {
        half_extents: Vec3::new(2.0, 0.75, 1.0),
    };
    assert!(close(frontal_area(&car, Vec3::X), 3.0, 1e-6));
    assert!(close(frontal_area(&car, -Vec3::Y), 8.0, 1e-6));
    assert!(close(frontal_area(&car, Vec3::Z), 6.0, 1e-6));
    // Along a body diagonal every face pair shows: (3 + 8 + 6) / √3.
    let diag = Vec3::ONE.normalize();
    assert!(close(frontal_area(&car, diag), 17.0 / 3f32.sqrt(), 1e-5));
    let cyl = ColliderShape::Cylinder {
        half_height: 1.0,
        radius: 0.5,
        axis: ShapeAxis::Z,
    };
    assert!(close(frontal_area(&cyl, Vec3::Z), PI * 0.25, 1e-6));
    assert!(close(frontal_area(&cyl, Vec3::X), 2.0, 1e-6));
    // A hull takes its bounding box; a compound sums its children (rotated into their frames).
    let hull = ColliderShape::ConvexHull {
        points: vec![
            Vec3::new(-2.0, -0.75, -1.0),
            Vec3::new(2.0, 0.75, 1.0),
            Vec3::ZERO,
        ],
    };
    assert!(close(frontal_area(&hull, Vec3::X), 3.0, 1e-6));
    let turned = Transform {
        rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
        ..Transform::default()
    };
    let compound = ColliderShape::Compound {
        shapes: vec![(Transform::default(), car.clone()), (turned, car.clone())],
    };
    // The turned child shows its 4 × 1.5 side along X.
    assert!(close(frontal_area(&compound, Vec3::X), 3.0 + 6.0, 1e-5));
    assert_eq!(
        frontal_area(
            &ColliderShape::HeightField {
                nx: 2,
                nz: 2,
                heights: vec![0.0; 4],
                scale: Vec3::ONE,
            },
            Vec3::X
        ),
        0.0
    );
    assert_eq!(frontal_area(&car, Vec3::ZERO), 0.0, "no direction, no area");
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((WindFieldPlugin, WindWakePlugin));
    app.insert_resource(WindField {
        turbulence_override: Some(0.0),
        ..WindField::default()
    });
    app.insert_resource(SceneWind::manual([0.0, 0.0]));
    app
}

fn collider(shape: ColliderShape) -> Collider {
    Collider {
        shape,
        ..Collider::default()
    }
}

fn car_shape() -> ColliderShape {
    ColliderShape::Box {
        half_extents: Vec3::new(2.0, 0.75, 1.0),
    }
}

fn spawn_car(app: &mut App, at: Vec3, v: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            RigidBody::kinematic(),
            collider(car_shape()),
            Velocity {
                linear: v,
                angular: Vec3::ZERO,
            },
        ))
        .id()
}

fn sources(app: &App) -> Vec<WindSourceInstance> {
    app.world().resource::<WindField>().sources.clone()
}

/// A car at 15 m/s blows a bow ahead and a wake behind; slow, sensor, static, opted-out, tiny
/// and self-sourced bodies add nothing of their own.
#[test]
fn a_moving_body_blows_a_wake() {
    let mut app = app();
    let car = spawn_car(&mut app, Vec3::new(0.0, 1.0, 0.0), Vec3::new(15.0, 0.0, 0.0));
    // None of these offers a wake.
    spawn_car(&mut app, Vec3::new(50.0, 1.0, 0.0), Vec3::new(0.5, 0.0, 0.0));
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(-50.0, 1.0, 0.0)),
        RigidBody::kinematic(),
        Collider {
            sensor: true,
            ..collider(car_shape())
        },
        Velocity {
            linear: Vec3::X * 15.0,
            angular: Vec3::ZERO,
        },
    ));
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 1.0, 50.0)),
        RigidBody::static_body(),
        collider(car_shape()),
        Velocity {
            linear: Vec3::X * 15.0,
            angular: Vec3::ZERO,
        },
    ));
    let off = spawn_car(&mut app, Vec3::new(0.0, 1.0, -50.0), Vec3::X * 15.0);
    app.world_mut().entity_mut(off).insert(WindWake::Off);
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 1.0, 80.0)),
        RigidBody::dynamic(),
        collider(ColliderShape::Sphere { radius: 0.05 }),
        Velocity {
            linear: Vec3::X * 300.0,
            angular: Vec3::ZERO,
        },
    ));
    let authored = spawn_car(&mut app, Vec3::new(0.0, 1.0, -80.0), Vec3::X * 15.0);
    app.world_mut().entity_mut(authored).insert(WindSource {
        kind: WindSourceKind::Radial {
            strength_m_per_s: 2.0,
            radius_m: 3.0,
        },
        gameplay: false,
    });
    let fixed_area = spawn_car(&mut app, Vec3::new(0.0, 1.0, 120.0), Vec3::Z * 4.0);
    app.world_mut()
        .entity_mut(fixed_area)
        .insert(WindWake::FrontalArea(2.0));
    app.world_mut().run_schedule(FixedUpdate);

    let list = sources(&app);
    let ids: Vec<u64> = list.iter().map(|s| s.id).collect();
    println!("sources: {ids:?}");
    assert_eq!(
        list.len(),
        3,
        "the car, the authored source and the fixed-area body: {list:?}"
    );
    let wake = list
        .iter()
        .find(|s| s.id == car.to_bits())
        .expect("the car's wake");
    match wake.source.kind {
        WindSourceKind::Vehicle {
            velocity_m_per_s,
            frontal_area_m2,
        } => {
            assert_eq!(velocity_m_per_s, Vec3::new(15.0, 0.0, 0.0));
            assert!(
                close(frontal_area_m2, 3.0, 1e-6),
                "1.5 × 2 m nose: {frontal_area_m2}"
            );
        }
        other => panic!("a vehicle wake, got {other:?}"),
    }
    assert!(!wake.source.gameplay);
    assert_eq!(wake.position, [0.0, 1.0, 0.0]);
    let own = list
        .iter()
        .find(|s| s.id == authored.to_bits())
        .expect("authored source");
    assert!(
        matches!(own.source.kind, WindSourceKind::Radial { .. }),
        "an authored source replaces the wake"
    );
    let fixed = list
        .iter()
        .find(|s| s.id == fixed_area.to_bits())
        .expect("fixed area");
    assert!(matches!(
        fixed.source.kind,
        WindSourceKind::Vehicle { frontal_area_m2, .. } if frontal_area_m2 == 2.0
    ));

    // The field blows along the car's travel ahead of it and behind it, and is still far away.
    let field = app.world().resource::<WindField>().clone();
    let ahead = field.sample([2.0, 1.0, 0.0], field.tick).velocity;
    let behind = field.sample([-4.0, 1.0, 0.0], field.tick).velocity;
    let far = field.sample([0.0, 1.0, 40.0], field.tick).velocity;
    println!("ahead {ahead:?} behind {behind:?} far {far:?}");
    assert!(ahead[0] > 0.5, "pushed bow: {ahead:?}");
    assert!(behind[0] > 0.5, "following wake: {behind:?}");
    assert!(far[0].abs() < 1e-3, "nothing 40 m to the side: {far:?}");
}

/// A kinematic body moved only by its `Transform` (no `Velocity`) gets the velocity of its
/// motion over the field's ticks; once it stops, its wake goes.
#[test]
fn a_body_without_velocity_is_measured() {
    let mut app = app();
    let e = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            RigidBody::kinematic(),
            collider(car_shape()),
        ))
        .id();
    app.world_mut().run_schedule(FixedUpdate);
    assert!(sources(&app).is_empty(), "no history yet, no speed");
    for _ in 0..3 {
        app.world_mut()
            .get_mut::<Transform>(e)
            .expect("car")
            .translation
            .z += 0.25;
        app.world_mut().run_schedule(FixedUpdate);
    }
    let list = sources(&app);
    assert_eq!(list.len(), 1);
    let WindSourceKind::Vehicle {
        velocity_m_per_s,
        frontal_area_m2,
    } = list[0].source.kind
    else {
        panic!("a vehicle wake");
    };
    // 0.25 m per tick at 60 Hz = 15 m/s along Z, nose 4 × 1.5 m.
    assert!(
        close(velocity_m_per_s.z, 15.0, 1e-4) && velocity_m_per_s.x == 0.0,
        "{velocity_m_per_s:?}"
    );
    assert!(close(frontal_area_m2, 6.0, 1e-6), "{frontal_area_m2}");
    app.world_mut().run_schedule(FixedUpdate);
    assert!(sources(&app).is_empty(), "stopped: no wake");
}

/// A body whose colliders sit on child entities (the physics attaches them to it) blows a wake
/// with their summed silhouette; a sensor child adds nothing, and a body with no non-sensor
/// collider anywhere blows none.
#[test]
fn child_colliders_count_for_their_body() {
    use regia_scene::GlobalTransform;
    let mut app = app();
    let truck = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            RigidBody::kinematic(),
            Velocity {
                linear: Vec3::X * 12.0,
                angular: Vec3::ZERO,
            },
        ))
        .id();
    // A cab (1.5 × 2 m nose) and, one level further down, a trailer box (2.5 × 2.5 m).
    let cab = app
        .world_mut()
        .spawn((
            Transform::default(),
            GlobalTransform::default(),
            collider(car_shape()),
            ChildOf(truck),
        ))
        .id();
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        collider(ColliderShape::Box {
            half_extents: Vec3::new(4.0, 1.25, 1.25),
        }),
        ChildOf(cab),
    ));
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        Collider {
            sensor: true,
            ..collider(ColliderShape::Sphere { radius: 5.0 })
        },
        ChildOf(truck),
    ));
    // A moving body with only a sensor child: no wake.
    let ghost = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 60.0)),
            RigidBody::kinematic(),
            Velocity {
                linear: Vec3::X * 12.0,
                angular: Vec3::ZERO,
            },
        ))
        .id();
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        Collider {
            sensor: true,
            ..collider(car_shape())
        },
        ChildOf(ghost),
    ));
    app.world_mut().run_schedule(FixedUpdate);
    let list = sources(&app);
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0].id, truck.to_bits());
    let WindSourceKind::Vehicle { frontal_area_m2, .. } = list[0].source.kind else {
        panic!("a vehicle wake");
    };
    assert!(
        close(frontal_area_m2, 3.0 + 6.25, 1e-6),
        "cab + trailer: {frontal_area_m2}"
    );
}

/// Without a field nothing is offered; with a field but nobody advancing it the offers do not
/// pile up (each tick withdraws the last tick's).
#[test]
fn offers_never_pile_up() {
    let mut app = App::new();
    app.add_plugins(WindWakePlugin);
    spawn_car(&mut app, Vec3::ZERO, Vec3::X * 15.0);
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<WindAutoSources>().sources.is_empty());
    app.insert_resource(WindField::default());
    for _ in 0..10 {
        app.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(app.world().resource::<WindAutoSources>().sources.len(), 1);
}

/// Two runs of the same scene give the same source list bit for bit (spec 141 § 13).
#[test]
fn wakes_are_deterministic() {
    let run = || {
        let mut app = app();
        for i in 0..6 {
            let a = i as f32;
            spawn_car(
                &mut app,
                Vec3::new(a * 7.0, 1.0, -a * 3.0),
                Vec3::new(3.0 + a, 0.0, a * 0.5),
            );
        }
        let mut out = Vec::new();
        for _ in 0..30 {
            app.world_mut().run_schedule(FixedUpdate);
            out.push(sources(&app));
        }
        out
    };
    assert_eq!(run(), run());
}
