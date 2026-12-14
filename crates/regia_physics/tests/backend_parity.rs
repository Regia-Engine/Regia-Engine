// SPDX-License-Identifier: MPL-2.0
//! Backend parity: each scene runs on the reference and the candidate backend through the
//! public facade, and the query hits, per-tick events and rest poses must agree within the
//! tolerances of `parity_support` (ADR-14239, spec 15 "Backends"). With rapier as the only
//! backend the run compares rapier against rapier, so a red scene here is a determinism or
//! harness fault; the comparator tests at the end show the tolerances do reject differences.
//!
//! Every scene also checks that it observed what it is about (a hinge at its limit, a fast body
//! stopped by a thin wall), so a scene that silently stopped exercising its feature fails.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod parity_support;

use parity_support::{Backend, EventKind, Hit, Observation, Pose, Scene, assert_parity, diff, rotation_deg};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::{
    ActiveEvents, Collider, ColliderShape, Joint, JointKind, JointNoContacts, QueryFilter, RigidBody,
    ShapeAxis, Velocity,
};
use regia_scene::Transform;

fn boxed(x: f32, y: f32, z: f32) -> ColliderShape {
    ColliderShape::Box {
        half_extents: Vec3::new(x, y, z),
    }
}

fn collider(shape: ColliderShape) -> Collider {
    Collider {
        shape,
        active_events: ActiveEvents {
            collision: true,
            contact_force: false,
        },
        ..Collider::default()
    }
}

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, y, z))
}

/// A static floor, top face at y = 0.
fn floor(s: &mut Scene) -> Entity {
    s.spawn(
        "floor",
        (
            at(0.0, -0.5, 0.0),
            RigidBody::static_body(),
            collider(boxed(20.0, 0.5, 20.0)),
        ),
    )
}

/// One static body of every convex primitive and a hull, in a row along X at y = 0.
fn mixed_shapes(s: &mut Scene) {
    let shapes = [
        ("box", boxed(0.8, 0.6, 0.7)),
        ("sphere", ColliderShape::Sphere { radius: 0.9 }),
        (
            "capsule",
            ColliderShape::Capsule {
                half_height: 0.5,
                radius: 0.5,
                axis: ShapeAxis::Z,
            },
        ),
        (
            "cylinder",
            ColliderShape::Cylinder {
                half_height: 0.7,
                radius: 0.6,
                axis: ShapeAxis::Y,
            },
        ),
        (
            "cone",
            ColliderShape::Cone {
                half_height: 0.8,
                radius: 0.8,
                axis: ShapeAxis::Y,
            },
        ),
        (
            "hull",
            ColliderShape::ConvexHull {
                points: vec![
                    Vec3::new(-0.8, -0.6, -0.7),
                    Vec3::new(0.9, -0.6, -0.5),
                    Vec3::new(0.0, -0.6, 0.9),
                    Vec3::new(0.1, 0.9, 0.0),
                ],
            },
        ),
    ];
    for (i, (label, shape)) in shapes.into_iter().enumerate() {
        let x = -7.5 + 3.0 * i as f32;
        let tilt = Quat::from_rotation_y(0.3 * i as f32);
        s.spawn(
            label,
            (
                Transform {
                    translation: Vec3::new(x, 0.0, 0.0),
                    rotation: tilt,
                    ..Transform::IDENTITY
                },
                RigidBody::static_body(),
                collider(shape),
            ),
        );
    }
    s.run(2);
}

#[test]
fn ray_grid_over_mixed_shapes() {
    let obs = assert_parity("ray grid", |b| {
        let mut s = Scene::new(b);
        mixed_shapes(&mut s);
        for xi in 0..44 {
            for z in [-0.4, 0.0, 0.35] {
                let origin = Vec3::new(-9.5 + 0.5 * xi as f32, 10.0, z);
                let hit = s.queries().raycast(origin, Vec3::NEG_Y, 20.0, QueryFilter::new());
                s.record_ray(hit);
            }
        }
        for y in [-0.3, 0.0, 0.25] {
            for dir in [Vec3::X, Vec3::new(1.0, 0.05, 0.02)] {
                let origin = Vec3::new(-12.0, y, 0.1);
                let hits = s.queries().raycast_all(origin, dir, 30.0, QueryFilter::new());
                s.record_ray_all(hits);
            }
        }
        s.obs.clone()
    });
    let hits = obs.closest.iter().flatten().count();
    assert!(hits >= 30, "only {hits} grid rays hit");
    assert!(
        obs.all.iter().any(|h| h.len() >= 5),
        "a horizontal ray crosses the row: {:?}",
        obs.all
    );
}

#[test]
fn shape_cast_sweep() {
    let obs = assert_parity("shape-cast sweep", |b| {
        let mut s = Scene::new(b);
        mixed_shapes(&mut s);
        let casters = [
            ColliderShape::Sphere { radius: 0.3 },
            boxed(0.3, 0.2, 0.25),
            ColliderShape::Capsule {
                half_height: 0.3,
                radius: 0.2,
                axis: ShapeAxis::X,
            },
        ];
        for shape in &casters {
            for xi in 0..22 {
                let from = at(-9.0 + xi as f32, 8.0, 0.15);
                let hit = s
                    .queries()
                    .shapecast(shape, from, Vec3::NEG_Y, 15.0, QueryFilter::new());
                s.record_cast(hit);
            }
            for y in [-0.4, 0.1, 0.5] {
                let from = Transform {
                    translation: Vec3::new(-12.0, y, -0.1),
                    rotation: Quat::from_rotation_x(0.4),
                    ..Transform::IDENTITY
                };
                let hit = s
                    .queries()
                    .shapecast(shape, from, Vec3::X, 30.0, QueryFilter::new());
                s.record_cast(hit);
            }
        }
        s.obs.clone()
    });
    let hits = obs.closest.iter().flatten().count();
    assert!(hits >= 30, "only {hits} casts hit");
}

#[test]
fn overlap_boxes_and_closest_points() {
    let obs = assert_parity("overlap boxes", |b| {
        let mut s = Scene::new(b);
        mixed_shapes(&mut s);
        for xi in 0..12 {
            let x = -9.0 + 1.6 * xi as f32;
            let pose = Transform {
                translation: Vec3::new(x, 0.2, 0.0),
                rotation: Quat::from_rotation_z(0.2 * xi as f32),
                ..Transform::IDENTITY
            };
            let hits = s
                .queries()
                .overlap(&boxed(0.9, 0.9, 0.9), pose, QueryFilter::new());
            s.record_overlap(hits);
            let hits = s.queries().overlap_aabb(
                Vec3::new(x - 1.2, -1.0, -1.0),
                Vec3::new(x + 1.2, 1.0, 1.0),
                QueryFilter::new(),
            );
            s.record_overlap(hits);
            let point = s
                .queries()
                .closest_point(Vec3::new(x, 1.5, 0.3), 3.0, QueryFilter::new());
            s.record_point(point);
        }
        s.obs.clone()
    });
    assert!(
        obs.overlaps.iter().filter(|o| !o.is_empty()).count() >= 10,
        "{:?}",
        obs.overlaps
    );
    assert!(obs.closest.iter().flatten().count() >= 8);
}

#[test]
fn stack_settles() {
    let obs = assert_parity("stack settling", |b| {
        let mut s = Scene::new(b);
        floor(&mut s);
        let boxes: Vec<Entity> = (0..5)
            .map(|i| {
                s.spawn(
                    &format!("box{i}"),
                    (
                        at(0.0, 0.5 + 1.02 * i as f32, 0.0),
                        RigidBody::dynamic(),
                        collider(boxed(0.5, 0.5, 0.5)),
                    ),
                )
            })
            .collect();
        s.run(240);
        for e in boxes {
            s.record_pose(e);
        }
        s.obs.clone()
    });
    let top = &obs.poses[4];
    assert!(
        (top.translation.y - 4.5).abs() < 0.05,
        "the stack did not stand: {top:?}"
    );
    assert!(!obs.events_of(EventKind::Started).is_empty());
}

/// A box on a static slope tilted by `angle` about Z (the +X end high), both with `friction`.
fn slope(b: Backend, angle: f32, friction: f32, ticks: &[u32]) -> Observation {
    let mut s = Scene::new(b);
    let rot = Quat::from_rotation_z(angle);
    let center = Vec3::new(0.0, 0.0, 0.0);
    s.spawn(
        "slope",
        (
            Transform {
                translation: center,
                rotation: rot,
                ..Transform::IDENTITY
            },
            RigidBody::static_body(),
            Collider {
                friction,
                ..collider(boxed(10.0, 0.25, 3.0))
            },
        ),
    );
    let block = s.spawn(
        "block",
        (
            Transform {
                translation: center + rot * Vec3::new(6.0, 0.25 + 0.3 + 0.005, 0.0),
                rotation: rot,
                ..Transform::IDENTITY
            },
            RigidBody::dynamic(),
            Collider {
                friction,
                ..collider(boxed(0.3, 0.3, 0.3))
            },
        ),
    );
    s.record_pose(block);
    let mut done = 0;
    for &t in ticks {
        s.run(t - done);
        done = t;
        s.record_pose(block);
    }
    s.obs.clone()
}

fn travel(obs: &Observation) -> f32 {
    let first = obs.poses.first().map(|p| p.translation).unwrap_or_default();
    let last = obs.poses.last().map(|p| p.translation).unwrap_or_default();
    (last - first).length()
}

#[test]
fn slope_where_friction_holds() {
    let obs = assert_parity("slope holds", |b| slope(b, 15f32.to_radians(), 1.0, &[120]));
    assert!(travel(&obs) < 0.05, "the block slid: {:?}", obs.poses);
}

#[test]
fn slope_where_the_block_slides() {
    let obs = assert_parity("slope slides", |b| {
        slope(b, 30f32.to_radians(), 0.0, &[30, 60, 90])
    });
    assert!(travel(&obs) > 3.0, "the block held: {:?}", obs.poses);
}

#[test]
fn restitution_bounce() {
    let obs = assert_parity("restitution bounce", |b| {
        let mut s = Scene::new(b);
        s.spawn(
            "floor",
            (
                at(0.0, -0.5, 0.0),
                RigidBody::static_body(),
                Collider {
                    restitution: 0.8,
                    ..collider(boxed(5.0, 0.5, 5.0))
                },
            ),
        );
        let ball = s.spawn(
            "ball",
            (
                at(0.0, 4.0, 0.0),
                RigidBody::dynamic(),
                Collider {
                    restitution: 0.8,
                    ..collider(ColliderShape::Sphere { radius: 0.5 })
                },
            ),
        );
        for _ in 0..18 {
            s.run(10);
            s.record_pose(ball);
        }
        s.obs.clone()
    });
    let landings = obs
        .events_of(EventKind::Started)
        .iter()
        .filter(|(_, a, b)| a == "ball" && b == "floor")
        .count();
    assert!(landings >= 2, "the ball did not bounce: {:?}", obs.events);
}

#[test]
fn body_through_a_sensor() {
    let obs = assert_parity("sensor pass", |b| {
        let mut s = Scene::new(b);
        floor(&mut s);
        s.spawn(
            "sensor",
            (
                at(0.0, 3.0, 0.0),
                RigidBody::static_body(),
                Collider {
                    sensor: true,
                    ..collider(boxed(1.0, 0.25, 1.0))
                },
            ),
        );
        s.spawn(
            "ball",
            (
                at(0.1, 6.0, 0.0),
                RigidBody::dynamic(),
                collider(ColliderShape::Sphere { radius: 0.3 }),
            ),
        );
        s.run(120);
        s.obs.clone()
    });
    let enter = obs.events_of(EventKind::Enter);
    let exit = obs.events_of(EventKind::Exit);
    assert_eq!(enter.len(), 1, "{:?}", obs.events);
    assert_eq!(exit.len(), 1, "{:?}", obs.events);
    assert_eq!((enter[0].1.as_str(), enter[0].2.as_str()), ("sensor", "ball"));
    assert!(enter[0].0 < exit[0].0, "enter after exit: {:?}", obs.events);
}

#[test]
fn kinematic_platform_carries_a_box() {
    let obs = assert_parity("kinematic platform", |b| {
        let mut s = Scene::new(b);
        let platform = s.spawn(
            "platform",
            (
                at(0.0, 0.0, 0.0),
                RigidBody::kinematic(),
                Collider {
                    friction: 1.0,
                    ..collider(boxed(1.5, 0.1, 1.5))
                },
            ),
        );
        let cargo = s.spawn(
            "cargo",
            (
                at(0.0, 0.36, 0.0),
                RigidBody::dynamic(),
                Collider {
                    friction: 1.0,
                    ..collider(boxed(0.25, 0.25, 0.25))
                },
            ),
        );
        s.run(30);
        for t in 1..=120u32 {
            s.set_translation(platform, Vec3::new(t as f32 / 60.0, 0.0, 0.0));
            s.tick();
            if t % 30 == 0 {
                s.record_pose(platform);
                s.record_pose(cargo);
            }
        }
        s.obs.clone()
    });
    let cargo = obs.poses.iter().rfind(|p| p.label == "cargo").unwrap();
    assert!(cargo.translation.x > 1.5, "the box was left behind: {cargo:?}");
    assert!(cargo.translation.y > 0.3, "the box fell off: {cargo:?}");
}

#[test]
fn hinge_swings_to_its_limit() {
    let obs = assert_parity("hinge limit", |b| {
        let mut s = Scene::new(b);
        let anchor = s.spawn("anchor", (at(0.0, 5.0, 0.0), RigidBody::static_body()));
        let bar = s.spawn(
            "bar",
            (
                at(1.0, 5.0, 0.0),
                RigidBody {
                    angular_damping: 2.0,
                    ..RigidBody::dynamic()
                },
                collider(boxed(1.0, 0.05, 0.05)),
                Joint {
                    kind: JointKind::Revolute {
                        axis: Vec3::Z,
                        limits: Some((-0.7, 0.7)),
                        motor: None,
                    },
                    connected: Entity::PLACEHOLDER,
                    anchor: Vec3::new(-1.0, 0.0, 0.0),
                    connected_anchor: Vec3::ZERO,
                    break_force: 0.0,
                },
                JointNoContacts,
            ),
        );
        if let Some(mut j) = s.app.world_mut().get_mut::<Joint>(bar) {
            j.connected = anchor;
        }
        s.run(300);
        s.record_pose(bar);
        s.obs.clone()
    });
    let bar = &obs.poses[0];
    let swing = rotation_deg(Quat::IDENTITY, bar.rotation);
    assert!(
        (30.0..50.0).contains(&swing),
        "the bar did not stop at its 40 degree limit: {swing} deg, {bar:?}"
    );
}

#[test]
fn mesh_drop() {
    let obs = assert_parity("mesh drop", |b| {
        let mut s = Scene::new(b);
        // A 12 m square in two triangles plus a ramp up to x = 6.
        let vertices = vec![
            Vec3::new(-6.0, 0.0, -6.0),
            Vec3::new(6.0, 0.0, -6.0),
            Vec3::new(6.0, 0.0, 6.0),
            Vec3::new(-6.0, 0.0, 6.0),
            Vec3::new(6.0, 2.0, -6.0),
            Vec3::new(6.0, 2.0, 6.0),
            Vec3::new(3.0, 0.0, -6.0),
            Vec3::new(3.0, 0.0, 6.0),
        ];
        let indices = vec![[0, 2, 1], [0, 3, 2], [6, 7, 5], [6, 5, 4]];
        s.spawn(
            "mesh",
            (
                at(0.0, 0.0, 0.0),
                RigidBody::static_body(),
                collider(ColliderShape::TriMesh { vertices, indices }),
            ),
        );
        let crate_box = s.spawn(
            "crate",
            (
                Transform {
                    translation: Vec3::new(-1.0, 2.0, 0.5),
                    rotation: Quat::from_rotation_y(0.4),
                    ..Transform::IDENTITY
                },
                RigidBody::dynamic(),
                collider(boxed(0.4, 0.4, 0.4)),
            ),
        );
        s.run(150);
        s.record_pose(crate_box);
        for x in [-4.0, 0.0, 4.0, 5.5] {
            let hit = s
                .queries()
                .raycast(Vec3::new(x, 5.0, 1.0), Vec3::NEG_Y, 10.0, QueryFilter::new());
            s.record_ray(hit);
        }
        s.obs.clone()
    });
    assert!((obs.poses[0].translation.y - 0.4).abs() < 0.02, "{:?}", obs.poses);
    assert!(
        obs.closest
            .iter()
            .flatten()
            .any(|h| h.label == "mesh" && h.distance < 4.0)
    );
}

#[test]
fn heightfield_drop() {
    let obs = assert_parity("height-field drop", |b| {
        let mut s = Scene::new(b);
        let n = 9usize;
        let heights = (0..n * n).map(|k| 0.15 * ((k % n + k / n) % 3) as f32).collect();
        s.spawn(
            "terrain",
            (
                at(0.0, 0.0, 0.0),
                RigidBody::static_body(),
                collider(ColliderShape::HeightField {
                    nx: n,
                    nz: n,
                    heights,
                    scale: Vec3::new(16.0, 1.0, 16.0),
                }),
            ),
        );
        let rock = s.spawn(
            "rock",
            (
                at(0.4, 3.0, -0.3),
                RigidBody::dynamic(),
                collider(boxed(0.5, 0.3, 0.5)),
            ),
        );
        s.run(180);
        s.record_pose(rock);
        for xi in 0..8 {
            let origin = Vec3::new(-7.0 + 2.0 * xi as f32, 5.0, 0.7 * xi as f32 - 3.0);
            let hit = s.queries().raycast(origin, Vec3::NEG_Y, 10.0, QueryFilter::new());
            s.record_ray(hit);
        }
        s.obs.clone()
    });
    let rock = &obs.poses[0];
    assert!(rock.translation.y > 0.1 && rock.translation.y < 1.0, "{rock:?}");
    assert!(
        obs.closest
            .iter()
            .flatten()
            .filter(|h| h.label == "terrain")
            .count()
            >= 6
    );
}

#[test]
fn fast_body_against_a_thin_wall() {
    let obs = assert_parity("thin wall", |b| {
        let mut s = Scene::new(b);
        s.spawn(
            "wall",
            (
                at(5.0, 1.0, 0.0),
                RigidBody::static_body(),
                collider(boxed(0.05, 2.0, 2.0)),
            ),
        );
        let bullet = s.spawn(
            "bullet",
            (
                at(0.0, 1.0, 0.0),
                RigidBody {
                    ccd: true,
                    gravity_scale: 0.0,
                    ..RigidBody::dynamic()
                },
                collider(ColliderShape::Sphere { radius: 0.1 }),
                Velocity {
                    linear: Vec3::new(400.0, 0.0, 0.0),
                    angular: Vec3::ZERO,
                },
            ),
        );
        s.run(10);
        s.record_pose(bullet);
        s.obs.clone()
    });
    assert!(
        obs.poses[0].translation.x < 5.0,
        "the bullet tunnelled: {:?}",
        obs.poses
    );
    assert!(
        obs.events_of(EventKind::Started)
            .iter()
            .any(|(_, a, b)| a == "bullet" && b == "wall"),
        "{:?}",
        obs.events
    );
}

// ---------------------------------------------------------------------------
// The comparator rejects differences past the tolerances.
// ---------------------------------------------------------------------------

fn sample() -> Observation {
    let mut obs = Observation::default();
    obs.closest.push(Some(Hit {
        label: "a".into(),
        distance: 10.0,
        normal: Vec3::Y,
    }));
    obs.poses.push(Pose {
        label: "a".into(),
        translation: Vec3::new(1.0, 2.0, 3.0),
        rotation: Quat::IDENTITY,
    });
    obs.events
        .entry(3)
        .or_default()
        .insert((EventKind::Started, "a".into(), "b".into()));
    obs
}

#[test]
fn comparator_accepts_differences_inside_the_tolerances() {
    let a = sample();
    let mut b = sample();
    if let Some(Some(h)) = b.closest.first_mut() {
        h.distance += 0.0015; // under 1e-3 + 1e-3 × 10
        h.normal = Quat::from_rotation_z(0.8f32.to_radians()) * Vec3::Y;
    }
    b.poses[0].translation.x += 0.004;
    b.poses[0].rotation = Quat::from_rotation_y(0.8f32.to_radians());
    assert!(diff(&a, &b).is_empty(), "{:?}", diff(&a, &b));
}

/// One change applied to a copy of an observation.
type Edit = Box<dyn Fn(&mut Observation)>;

#[test]
fn comparator_rejects_each_kind_of_difference() {
    let a = sample();
    let cases: Vec<(&str, Edit)> = vec![
        (
            "entity",
            Box::new(|o| o.closest[0].as_mut().unwrap().label = "b".into()),
        ),
        (
            "distance",
            Box::new(|o| o.closest[0].as_mut().unwrap().distance += 0.03),
        ),
        (
            "normal",
            Box::new(|o| o.closest[0].as_mut().unwrap().normal = Quat::from_rotation_z(0.03) * Vec3::Y),
        ),
        ("miss", Box::new(|o| o.closest[0] = None)),
        ("translation", Box::new(|o| o.poses[0].translation.y += 0.006)),
        (
            "rotation",
            Box::new(|o| o.poses[0].rotation = Quat::from_rotation_x(0.03)),
        ),
        (
            "event tick",
            Box::new(|o| {
                let set = o.events.remove(&3).unwrap();
                o.events.insert(4, set);
            }),
        ),
        (
            "event set",
            Box::new(|o| {
                o.events
                    .get_mut(&3)
                    .unwrap()
                    .insert((EventKind::Ended, "a".into(), "b".into()));
            }),
        ),
    ];
    for (what, change) in cases {
        let mut b = sample();
        change(&mut b);
        assert!(!diff(&a, &b).is_empty(), "a {what} difference passed");
    }
}
