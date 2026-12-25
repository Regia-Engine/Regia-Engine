// SPDX-License-Identifier: MPL-2.0
//! Geometry-only contact queries and report-only contacts (ADR-16082) through the public facade
//! on the `phys_v2` backend: manifolds against analytic cases (sphere-sphere, box-box face, edge
//! on face and edge-edge, capsule on a flat and a sloped height field, convex hull on a triangle
//! mesh), depth sign conventions, result order, sweeps with time of impact, signed distance,
//! batch results equal to serial ones at every task size, and report-only pairs that receive no
//! solver response while their manifolds are reported.
//!
//! Provenance: elementary sphere, box, plane and segment geometry; behavior specified by Regia
//! specs/15 and ADR-16082.

#![cfg(all(feature = "phys_v2", not(feature = "rapier")))]

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::{
    Collider, ColliderShape, ContactManifold, ContactQueryError, ContactQueryOptions, PhysicsPlugin,
    PhysicsWorld, QueryFilter, ReportOnlyRules, RigidBody, ShapeAtPose, SweepInput, SweepOptions,
    WorldQueries,
};
use regia_scene::Transform;

const TOL: f32 = 1.0e-3;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

fn queries(app: &App) -> WorldQueries<'_> {
    WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: None,
    }
}

fn spawn_static(app: &mut App, at: Transform, shape: ColliderShape) -> Entity {
    app.world_mut()
        .spawn((
            at,
            RigidBody::static_body(),
            Collider {
                shape,
                ..Collider::default()
            },
        ))
        .id()
}

fn settle(app: &mut App) {
    for _ in 0..2 {
        app.update();
    }
}

fn boxed(h: f32) -> ColliderShape {
    ColliderShape::Box {
        half_extents: Vec3::splat(h),
    }
}

fn sphere(radius: f32) -> ColliderShape {
    ColliderShape::Sphere { radius }
}

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, y, z))
}

fn near(a: Vec3, b: Vec3, tol: f32) -> bool {
    (a - b).length() <= tol
}

fn overlap(app: &App, shape: &ColliderShape, pose: Transform) -> Vec<ContactManifold> {
    queries(app)
        .overlap_contacts(shape, pose, ContactQueryOptions::default(), QueryFilter::new())
        .expect("valid query")
}

#[test]
fn sphere_sphere_matches_analytic_contact() {
    let mut app = app();
    let other = spawn_static(&mut app, Transform::default(), sphere(1.0));
    settle(&mut app);
    let m = overlap(&app, &sphere(0.5), at(1.2, 0.0, 0.0));
    assert_eq!(m.len(), 1, "{m:?}");
    let m = &m[0];
    assert_eq!(m.entity, other);
    assert!(
        near(m.normal, -Vec3::X, TOL),
        "normal points from the query to the other: {:?}",
        m.normal
    );
    assert_eq!(m.points().len(), 1);
    let p = m.points()[0];
    assert!((p.separation - (1.2 - 1.5)).abs() < TOL, "{}", p.separation);
    assert!((p.depth() - 0.3).abs() < TOL);
    assert!(
        near(p.on_query, Vec3::new(0.7, 0.0, 0.0), TOL),
        "{:?}",
        p.on_query
    );
    assert!(
        near(p.on_other, Vec3::new(1.0, 0.0, 0.0), TOL),
        "{:?}",
        p.on_other
    );
    assert!(near(p.point, Vec3::new(0.85, 0.0, 0.0), TOL), "{:?}", p.point);
    assert_eq!(p.triangle_index, None);
}

#[test]
fn box_box_face_contact_has_four_points() {
    let mut app = app();
    spawn_static(&mut app, Transform::default(), boxed(1.0));
    settle(&mut app);
    let m = overlap(&app, &boxed(0.5), at(0.0, 1.4, 0.0));
    assert_eq!(m.len(), 1, "{m:?}");
    assert!(near(m[0].normal, -Vec3::Y, TOL), "{:?}", m[0].normal);
    assert_eq!(m[0].points().len(), 4, "{:?}", m[0].points());
    for p in m[0].points() {
        assert!((p.separation + 0.1).abs() < TOL, "{}", p.separation);
        assert!(
            p.point.x.abs() <= 0.5 + TOL && p.point.z.abs() <= 0.5 + TOL,
            "{:?}",
            p.point
        );
        assert!(
            (p.on_other.y - 1.0).abs() < TOL,
            "on the other box's top face: {:?}",
            p.on_other
        );
        assert!(
            (p.on_query.y - 0.9).abs() < TOL,
            "on the query box's bottom face: {:?}",
            p.on_query
        );
    }
    // Feature ids tell the four corners apart.
    let mut ids: Vec<u32> = m[0].points().iter().map(|p| p.feature_id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4, "{ids:?}");
}

#[test]
fn box_edge_on_face_contact_lies_on_the_edge() {
    let mut app = app();
    spawn_static(&mut app, Transform::default(), boxed(1.0));
    settle(&mut app);
    let edge = 0.5 * std::f32::consts::SQRT_2;
    let pose = Transform {
        translation: Vec3::new(0.0, 1.0 + edge - 0.05, 0.0),
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
        ..Transform::default()
    };
    let m = overlap(&app, &boxed(0.5), pose);
    assert_eq!(m.len(), 1, "{m:?}");
    assert!(near(m[0].normal, -Vec3::Y, TOL), "{:?}", m[0].normal);
    assert!(
        !m[0].points().is_empty() && m[0].points().len() <= 2,
        "{:?}",
        m[0].points()
    );
    for p in m[0].points() {
        assert!((p.separation + 0.05).abs() < 2.0 * TOL, "{}", p.separation);
        assert!(
            p.on_query.x.abs() < TOL,
            "on the query's lower edge: {:?}",
            p.on_query
        );
    }
}

#[test]
fn box_edge_edge_contact_is_one_point() {
    let mut app = app();
    let ridge = Transform {
        rotation: Quat::from_rotation_x(std::f32::consts::FRAC_PI_4),
        ..Transform::default()
    };
    spawn_static(&mut app, ridge, boxed(1.0));
    settle(&mut app);
    let top = std::f32::consts::SQRT_2;
    let edge = 0.5 * std::f32::consts::SQRT_2;
    let pose = Transform {
        translation: Vec3::new(0.0, top + edge - 0.05, 0.0),
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
        ..Transform::default()
    };
    let m = overlap(&app, &boxed(0.5), pose);
    assert_eq!(m.len(), 1, "{m:?}");
    assert!(
        near(m[0].normal, -Vec3::Y, TOL),
        "crossed edges give a vertical normal: {:?}",
        m[0].normal
    );
    assert_eq!(m[0].points().len(), 1, "{:?}", m[0].points());
    let p = m[0].points()[0];
    assert!((p.separation + 0.05).abs() < 2.0 * TOL, "{}", p.separation);
    assert!(
        near(p.point, Vec3::new(0.0, top - 0.025, 0.0), 2.0 * TOL),
        "{:?}",
        p.point
    );
}

fn heightfield(slope_per_column: f32) -> ColliderShape {
    let (nx, nz) = (5usize, 5usize);
    let mut heights = vec![0.0; nx * nz];
    for j in 0..nz {
        for i in 0..nx {
            heights[i + j * nx] = slope_per_column * j as f32;
        }
    }
    ColliderShape::HeightField {
        nx,
        nz,
        heights,
        scale: Vec3::new(10.0, 1.0, 10.0),
    }
}

fn capsule() -> ColliderShape {
    ColliderShape::Capsule {
        half_height: 0.5,
        radius: 0.3,
        axis: Default::default(),
    }
}

#[test]
fn capsule_on_flat_heightfield() {
    let mut app = app();
    spawn_static(&mut app, Transform::default(), heightfield(0.0));
    settle(&mut app);
    // Upright capsule whose lower cap reaches 0.1 m below the ground, inside one triangle: the
    // 2.5 m cells' edges and diagonals are all at least 0.46 m from (1.25, 0.6).
    let m = overlap(&app, &capsule(), at(1.25, 0.7, 0.6));
    assert!(!m.is_empty());
    for manifold in &m {
        assert!(near(manifold.normal, -Vec3::Y, TOL), "{:?}", manifold.normal);
        for p in manifold.points() {
            assert!((p.separation + 0.1).abs() < TOL, "{}", p.separation);
            assert!(
                p.triangle_index.is_some(),
                "height field points name their triangle"
            );
            assert!(p.on_other.y.abs() < TOL, "{:?}", p.on_other);
        }
    }
}

#[test]
fn capsule_on_sloped_heightfield() {
    let mut app = app();
    // 0.25 m per 2.5 m column: a 0.1 slope rising along +X, 0.5 m high at x = 0. The capsule
    // stands inside one triangle, away from every cell edge and diagonal.
    spawn_static(&mut app, Transform::default(), heightfield(0.25));
    settle(&mut app);
    let up = Vec3::new(-0.1, 1.0, 0.0).normalize();
    let len = 1.01f32.sqrt();
    let (x, z) = (1.25, 0.6);
    let bottom = 0.5 + 0.1 * x + (0.3 - 0.05) * len;
    let m = overlap(&app, &capsule(), at(x, bottom + 0.5, z));
    assert!(!m.is_empty());
    let deepest = m.iter().map(|m| m.min_separation()).fold(f32::INFINITY, f32::min);
    assert!((deepest + 0.05).abs() < 2.0 * TOL, "{deepest}");
    for manifold in &m {
        assert!(near(manifold.normal, -up, TOL), "{:?}", manifold.normal);
    }
}

#[test]
fn convex_hull_on_trimesh() {
    let mut app = app();
    let floor = ColliderShape::TriMesh {
        vertices: vec![
            Vec3::new(-5.0, 0.0, -5.0),
            Vec3::new(5.0, 0.0, -5.0),
            Vec3::new(5.0, 0.0, 5.0),
            Vec3::new(-5.0, 0.0, 5.0),
        ],
        indices: vec![[0, 2, 1], [0, 3, 2]],
    };
    spawn_static(&mut app, Transform::default(), floor);
    settle(&mut app);
    let octahedron = ColliderShape::ConvexHull {
        points: vec![
            Vec3::new(0.5, 0.0, 0.0),
            Vec3::new(-0.5, 0.0, 0.0),
            Vec3::new(0.0, 0.5, 0.0),
            Vec3::new(0.0, -0.5, 0.0),
            Vec3::new(0.0, 0.0, 0.5),
            Vec3::new(0.0, 0.0, -0.5),
        ],
    };
    let m = overlap(&app, &octahedron, at(0.3, 0.45, 0.7));
    assert!(!m.is_empty());
    let deepest = m.iter().map(|m| m.min_separation()).fold(f32::INFINITY, f32::min);
    assert!(
        (deepest + 0.05).abs() < TOL,
        "the lower vertex is 0.05 m deep: {deepest}"
    );
    for manifold in &m {
        assert!(near(manifold.normal, -Vec3::Y, TOL), "{:?}", manifold.normal);
        for p in manifold.points() {
            assert!(matches!(p.triangle_index, Some(0 | 1)), "{:?}", p.triangle_index);
        }
    }
}

#[test]
fn depth_sign_conventions() {
    let mut app = app();
    spawn_static(&mut app, Transform::default(), sphere(1.0));
    settle(&mut app);
    let q = queries(&app);
    // 0.01 m apart: nothing without a margin, a positive separation inside one.
    let gap = at(1.51, 0.0, 0.0);
    assert!(overlap(&app, &sphere(0.5), gap).is_empty());
    let within = q
        .overlap_contacts(
            &sphere(0.5),
            gap,
            ContactQueryOptions { margin: 0.02 },
            QueryFilter::new(),
        )
        .expect("valid");
    let p = within[0].points()[0];
    assert!((p.separation - 0.01).abs() < TOL && p.depth() == 0.0, "{p:?}");

    // Signed distance: negative depth when overlapping, positive gap when apart, normal from the
    // query toward the other in both cases.
    let inside = q
        .closest_signed_distance(&sphere(0.5), at(1.2, 0.0, 0.0), 1.0, QueryFilter::new())
        .expect("valid")
        .expect("in range");
    assert!((inside.distance + 0.3).abs() < TOL, "{}", inside.distance);
    assert!(near(inside.normal, -Vec3::X, TOL), "{:?}", inside.normal);
    let apart = q
        .closest_signed_distance(&sphere(0.5), at(2.0, 0.0, 0.0), 1.0, QueryFilter::new())
        .expect("valid")
        .expect("in range");
    assert!((apart.distance - 0.5).abs() < TOL, "{}", apart.distance);
    assert!(near(apart.normal, -Vec3::X, TOL), "{:?}", apart.normal);
    assert!(
        near(apart.on_query, Vec3::new(1.5, 0.0, 0.0), TOL),
        "{:?}",
        apart.on_query
    );
    assert!(
        near(apart.on_other, Vec3::new(1.0, 0.0, 0.0), TOL),
        "{:?}",
        apart.on_other
    );
    assert!(
        q.closest_signed_distance(&sphere(0.5), at(5.0, 0.0, 0.0), 1.0, QueryFilter::new())
            .expect("valid")
            .is_none()
    );
}

#[test]
fn invalid_inputs_are_errors() {
    let mut app = app();
    spawn_static(&mut app, Transform::default(), sphere(1.0));
    settle(&mut app);
    let q = queries(&app);
    let mesh = ColliderShape::TriMesh {
        vertices: vec![Vec3::ZERO, Vec3::X, Vec3::Z],
        indices: vec![[0, 1, 2]],
    };
    let err = q.overlap_contacts(
        &mesh,
        Transform::default(),
        ContactQueryOptions::default(),
        QueryFilter::new(),
    );
    assert_eq!(err, Err(ContactQueryError::InvalidShape));
    let bad = at(f32::NAN, 0.0, 0.0);
    let err = q.overlap_contacts(
        &sphere(0.5),
        bad,
        ContactQueryOptions::default(),
        QueryFilter::new(),
    );
    assert_eq!(err, Err(ContactQueryError::InvalidInput));
    let err = q.sweep_contacts(
        &sphere(0.5),
        Transform::default(),
        Vec3::ZERO,
        1.0,
        SweepOptions::default(),
        QueryFilter::new(),
    );
    assert_eq!(err, Err(ContactQueryError::InvalidInput));
}

/// A field of statics around the origin, spawned in a scrambled order.
fn clutter(app: &mut App) -> Vec<Entity> {
    let mut out = Vec::new();
    for k in 0..25u32 {
        let s = (k * 7) % 25;
        let (x, z) = ((s % 5) as f32 * 0.9 - 1.8, (s / 5) as f32 * 0.9 - 1.8);
        let shape = if s.is_multiple_of(2) {
            boxed(0.4)
        } else {
            sphere(0.45)
        };
        out.push(spawn_static(app, at(x, 0.0, z), shape));
    }
    out
}

#[test]
fn results_are_sorted_by_collider_then_part() {
    let mut app = app();
    clutter(&mut app);
    settle(&mut app);
    let m = overlap(&app, &boxed(1.2), at(0.1, 0.3, -0.2));
    assert!(m.len() > 4, "{}", m.len());
    for w in m.windows(2) {
        let a = (
            w[0].collider.raw,
            w[0].collider.generation,
            w[0].query_part,
            w[0].other_part,
        );
        let b = (
            w[1].collider.raw,
            w[1].collider.generation,
            w[1].query_part,
            w[1].other_part,
        );
        assert!(a <= b, "{a:?} then {b:?}");
    }
    assert_eq!(m, overlap(&app, &boxed(1.2), at(0.1, 0.3, -0.2)), "repeatable");
}

#[test]
fn collider_contacts_of_an_entity() {
    let mut app = app();
    let a = spawn_static(&mut app, Transform::default(), sphere(1.0));
    let b = spawn_static(&mut app, at(1.2, 0.0, 0.0), sphere(0.5));
    settle(&mut app);
    let m = queries(&app)
        .collider_contacts(b, ContactQueryOptions::default(), QueryFilter::new())
        .expect("b has a collider");
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].entity, a);
    assert!(near(m[0].normal, -Vec3::X, TOL), "{:?}", m[0].normal);
    assert!((m[0].points()[0].separation + 0.3).abs() < TOL);
}

#[test]
fn sweep_reports_time_of_impact_and_manifold() {
    let mut app = app();
    let top = spawn_static(&mut app, Transform::default(), boxed(1.0));
    let mid = spawn_static(&mut app, at(0.0, -3.0, 0.0), boxed(1.0));
    let low = spawn_static(&mut app, at(0.0, -6.0, 0.0), boxed(1.0));
    settle(&mut app);
    let q = queries(&app);
    let from = at(0.2, 5.0, 0.1);
    let first = q
        .sweep_contacts(
            &sphere(0.5),
            from,
            -Vec3::Y,
            20.0,
            SweepOptions::default(),
            QueryFilter::new(),
        )
        .expect("valid");
    assert_eq!(first.len(), 1);
    let hit = &first[0];
    assert_eq!(hit.entity, top);
    assert!((hit.toi - 3.5).abs() < TOL, "{}", hit.toi);
    assert!(near(hit.normal, -Vec3::Y, TOL), "{:?}", hit.normal);
    assert!(
        near(hit.on_other, Vec3::new(0.2, 1.0, 0.1), TOL),
        "{:?}",
        hit.on_other
    );
    assert!(
        near(hit.on_query, Vec3::new(0.2, 1.0, 0.1), TOL),
        "{:?}",
        hit.on_query
    );
    assert_eq!(hit.manifolds.len(), 1, "{:?}", hit.manifolds);
    let p = hit.manifolds[0].points()[0];
    assert!(
        p.separation.abs() < TOL,
        "depth about zero at impact: {}",
        p.separation
    );

    let all = q
        .sweep_contacts(
            &sphere(0.5),
            from,
            -Vec3::Y,
            20.0,
            SweepOptions {
                all_hits: true,
                ..SweepOptions::default()
            },
            QueryFilter::new(),
        )
        .expect("valid");
    let order: Vec<Entity> = all.iter().map(|h| h.entity).collect();
    assert_eq!(order, vec![top, mid, low]);
    assert!(all.windows(2).all(|w| w[0].toi <= w[1].toi));
    assert!((all[1].toi - 6.5).abs() < TOL && (all[2].toi - 9.5).abs() < TOL);
}

/// A mixed set of query shapes over a height field and the clutter field.
fn batch_scene() -> (App, Vec<ShapeAtPose>, Vec<SweepInput>) {
    let mut app = app();
    spawn_static(&mut app, at(0.0, -0.4, 0.0), heightfield(0.1));
    clutter(&mut app);
    settle(&mut app);
    let mut shapes = Vec::new();
    let mut sweeps = Vec::new();
    for k in 0..37u32 {
        let t = k as f32;
        let shape = match k % 3 {
            0 => sphere(0.3 + 0.01 * t),
            1 => boxed(0.25 + 0.005 * t),
            _ => capsule(),
        };
        let pose = Transform {
            translation: Vec3::new(
                (t * 0.37).sin() * 2.5,
                (t * 0.11).cos() * 0.4,
                (t * 0.53).cos() * 2.5,
            ),
            rotation: Quat::from_rotation_y(t * 0.3) * Quat::from_rotation_x(t * 0.17),
            ..Transform::default()
        };
        sweeps.push(SweepInput {
            shape: shape.clone(),
            from: Transform {
                translation: pose.translation + Vec3::new(0.0, 3.0, 0.0),
                ..pose
            },
            direction: Vec3::new((t * 0.7).sin() * 0.3, -1.0, (t * 0.9).cos() * 0.3),
            max_distance: 6.0,
        });
        shapes.push(ShapeAtPose { shape, pose });
    }
    (app, shapes, sweeps)
}

#[test]
fn batch_equals_serial_at_every_task_size() {
    let (app, shapes, sweeps) = batch_scene();
    let q = queries(&app);
    let options = ContactQueryOptions { margin: 0.01 };
    let sweep_options = SweepOptions {
        all_hits: true,
        ..SweepOptions::default()
    };
    let serial_overlap: Vec<_> = shapes
        .iter()
        .map(|s| q.overlap_contacts(&s.shape, s.pose, options, QueryFilter::new()))
        .collect();
    let serial_sweep: Vec<_> = sweeps
        .iter()
        .map(|s| {
            q.sweep_contacts(
                &s.shape,
                s.from,
                s.direction,
                s.max_distance,
                sweep_options,
                QueryFilter::new(),
            )
        })
        .collect();
    let serial_distance: Vec<_> = shapes
        .iter()
        .map(|s| q.signed_distance(&s.shape, s.pose, 0.5, QueryFilter::new()))
        .collect();
    assert!(
        serial_overlap
            .iter()
            .filter(|r| r.as_ref().is_ok_and(|m| !m.is_empty()))
            .count()
            > 10
    );
    assert!(
        serial_sweep
            .iter()
            .filter(|r| r.as_ref().is_ok_and(|m| !m.is_empty()))
            .count()
            > 10
    );

    let n = shapes.len();
    for workers in [1usize, 2, 4, 8] {
        let chunk = n.div_ceil(workers);
        assert_eq!(
            q.overlap_contacts_batch_chunked(&shapes, options, QueryFilter::new(), chunk),
            serial_overlap,
            "overlap at {workers} workers"
        );
        assert_eq!(
            q.sweep_contacts_batch_chunked(&sweeps, sweep_options, QueryFilter::new(), chunk),
            serial_sweep,
            "sweep at {workers} workers"
        );
        assert_eq!(
            q.signed_distance_batch_chunked(&shapes, 0.5, QueryFilter::new(), chunk),
            serial_distance,
            "distance at {workers} workers"
        );
    }
    assert_eq!(
        q.overlap_contacts_batch(&shapes, options, QueryFilter::new()),
        serial_overlap
    );
    assert_eq!(
        q.sweep_contacts_batch(&sweeps, sweep_options, QueryFilter::new()),
        serial_sweep
    );
    assert_eq!(
        q.signed_distance_batch(&shapes, 0.5, QueryFilter::new()),
        serial_distance
    );
}

fn floor_and_box(app: &mut App, with_floor: bool, box_y: f32) -> (Option<Entity>, Entity) {
    let floor = with_floor.then(|| {
        spawn_static(
            app,
            at(0.0, -0.5, 0.0),
            ColliderShape::Box {
                half_extents: Vec3::new(20.0, 0.5, 20.0),
            },
        )
    });
    let body = app
        .world_mut()
        .spawn((
            at(0.0, box_y, 0.0),
            RigidBody::dynamic(),
            Collider {
                shape: boxed(0.5),
                ..Collider::default()
            },
        ))
        .id();
    (floor, body)
}

fn height(app: &App, entity: Entity) -> f32 {
    app.world()
        .get::<Transform>(entity)
        .map_or(f32::NAN, |t| t.translation.y)
}

fn pair_rules(app: &App, a: Entity, b: Entity) -> ReportOnlyRules {
    let world = app.world().resource::<PhysicsWorld>();
    let mut rules = ReportOnlyRules::default();
    rules.add_pair(
        world.collider_of(a).expect("collider a"),
        world.collider_of(b).expect("collider b"),
    );
    rules
}

#[test]
fn report_only_pair_gets_no_solver_response() {
    // Reference: the same box with no floor at all falls freely.
    let mut free = app();
    let (_, free_box) = floor_and_box(&mut free, false, 1.0);
    let mut test = app();
    let (floor, body) = floor_and_box(&mut test, true, 1.0);
    let floor = floor.expect("floor");
    free.update();
    test.update();
    let rules = pair_rules(&test, floor, body);
    test.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_report_only_rules(rules);

    let mut reported_steps = 0;
    for _ in 0..90 {
        free.update();
        test.update();
        let (yf, yt) = (height(&free, free_box), height(&test, body));
        assert!(
            (yf - yt).abs() < 1.0e-5,
            "no impulse from the floor: free {yf}, report-only {yt}"
        );
        let world = test.world().resource::<PhysicsWorld>();
        let reported = world.reported_contacts();
        if !reported.is_empty() {
            reported_steps += 1;
            for r in reported {
                let pair = [r.entity_a, r.manifold.entity];
                assert!(pair.contains(&floor) && pair.contains(&body), "{pair:?}");
                assert!(r.manifold.min_separation() <= 0.0);
            }
        }
    }
    assert!(height(&test, body) < -1.0, "the box fell through the floor");
    assert!(
        reported_steps > 0,
        "the floor contact was reported while the box passed"
    );
}

#[test]
fn report_only_rules_drop_an_existing_contact() {
    let mut app = app();
    let (floor, body) = floor_and_box(&mut app, true, 0.6);
    let floor = floor.expect("floor");
    for _ in 0..60 {
        app.update();
    }
    let rest = height(&app, body);
    assert!((rest - 0.5).abs() < 0.02, "rests on the floor first: {rest}");
    let rules = pair_rules(&app, floor, body);
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_report_only_rules(rules);
    app.update();
    let reported = app.world().resource::<PhysicsWorld>().reported_contacts().len();
    assert!(reported > 0, "the resting contact is reported");
    for _ in 0..60 {
        app.update();
    }
    assert!(
        height(&app, body) < -1.0,
        "the resting contact stopped pushing back"
    );

    // Clearing the rules restores the response for new contacts.
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_report_only_rules(ReportOnlyRules::default());
    app.update();
    assert!(
        app.world()
            .resource::<PhysicsWorld>()
            .reported_contacts()
            .is_empty()
    );
}

#[test]
fn report_only_group_without_layers_covers_every_pair() {
    let mut app = app();
    let (_, body) = floor_and_box(&mut app, true, 1.0);
    app.update();
    let mut rules = ReportOnlyRules::default();
    rules.groups = 1;
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_report_only_rules(rules);
    for _ in 0..90 {
        app.update();
    }
    assert!(height(&app, body) < -1.0, "group rule: no response");
}

#[test]
fn clearing_report_only_rules_restores_the_response() {
    let mut app = app();
    let (floor, body) = floor_and_box(&mut app, true, 0.6);
    let floor = floor.expect("floor");
    for _ in 0..60 {
        app.update();
    }
    let rules = pair_rules(&app, floor, body);
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_report_only_rules(rules);
    // A few unsupported steps: the box sinks a little, staying inside its broad-phase bounds, so
    // only the rule change itself can re-create the floor contact.
    for _ in 0..3 {
        app.update();
    }
    let sunk = height(&app, body);
    assert!(sunk < 0.5 && sunk > 0.3, "sank without support: {sunk}");
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_report_only_rules(ReportOnlyRules::default());
    for _ in 0..60 {
        app.update();
    }
    let rest = height(&app, body);
    assert!((rest - 0.5).abs() < 0.02, "the floor pushes back again: {rest}");
}
