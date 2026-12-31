// SPDX-License-Identifier: MPL-2.0
//! CCD ordering and geometry integration regressions.

use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::mesh::{Mesh, MeshData};
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::linalg::Transform;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Filter, Mode, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef,
};
use std::sync::Arc;

const DT: f32 = 1.0 / 60.0;

fn world(mode: Mode) -> World {
    World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        max_linear_speed: 1000.0,
        mode,
        ..WorldDef::default()
    })
}
fn add(world: &mut World, kind: BodyType, position: Vec3, shape: Shape, sensor: bool) -> BodyId {
    let mut def = BodyDef::new(kind, position, ShapeDef::new(shape));
    def.shape.is_sensor = sensor;
    def.shape.enable_sensor_events = true;
    if kind == BodyType::Dynamic {
        def.linear_velocity = Vec3::new(0.0, -500.0, 0.0);
        def.is_bullet = true;
    }
    world.create_body(&def).expect("valid CCD fixture")
}
fn mesh() -> Shape {
    Shape::mesh(Mesh::from_data(Arc::new(
        MeshData::create_grid(8, 8, 1.0, 1, true).expect("valid CCD fixture"),
    )))
}
fn height() -> Shape {
    Shape::height_field(
        HeightField::from_grid(
            HeightGrid::new(
                GridFrame {
                    origin: [-4.0, -4.0],
                    ..GridFrame::default()
                },
                HeightInterp::two_triangle(Diagonal::Rising),
                9,
                9,
                vec![0.0; 81],
            )
            .expect("valid CCD fixture"),
        )
        .expect("valid CCD fixture"),
    )
}
fn compound(children: Vec<(Shape, Vec3)>) -> Shape {
    Shape::compound(
        Compound::new(
            children
                .into_iter()
                .map(|(shape, p)| CompoundChild::new(shape, Transform::new(p, Quaternion::IDENTITY)))
                .collect(),
        )
        .expect("valid CCD fixture"),
    )
}

#[test]
fn solid_events_use_fraction_before_body_ids() {
    let mut w = world(Mode::Strict);
    add(
        &mut w,
        BodyType::Static,
        Vec3::ZERO,
        Shape::cuboid(5.0, 0.05, 5.0),
        false,
    );
    let late = add(
        &mut w,
        BodyType::Dynamic,
        Vec3::new(-1.0, 5.0, 0.0),
        Shape::sphere(Vec3::ZERO, 0.1),
        false,
    );
    let early = add(
        &mut w,
        BodyType::Dynamic,
        Vec3::new(1.0, 1.0, 0.0),
        Shape::sphere(Vec3::ZERO, 0.1),
        false,
    );
    w.step(DT);
    let hits = w.continuous_hit_events();
    assert_eq!(hits.len(), 2);
    assert!(hits[0].fraction < hits[1].fraction);
    assert_eq!((hits[0].fast_body, hits[1].fast_body), (early, late));
}

#[test]
fn sensor_events_use_fraction_before_body_ids() {
    let mut w = world(Mode::Strict);
    let late = add(
        &mut w,
        BodyType::Static,
        Vec3::new(0.0, -2.0, 0.0),
        Shape::cuboid(5.0, 0.05, 5.0),
        true,
    );
    let early = add(
        &mut w,
        BodyType::Static,
        Vec3::new(0.0, 2.0, 0.0),
        Shape::cuboid(5.0, 0.05, 5.0),
        true,
    );
    add(
        &mut w,
        BodyType::Dynamic,
        Vec3::new(0.0, 4.0, 0.0),
        Shape::sphere(Vec3::ZERO, 0.1),
        false,
    );
    w.step(DT);
    let hits = w.continuous_sensor_hits();
    assert_eq!(hits.len(), 2);
    assert!(hits[0].fraction < hits[1].fraction);
    assert_eq!((hits[0].sensor_body, hits[1].sensor_body), (early, late));
}

fn catches(ground: Shape) {
    for mode in [Mode::Strict, Mode::Fast] {
        for projectile in [
            Shape::sphere(Vec3::ZERO, 0.1),
            Shape::cuboid(0.1, 0.1, 0.1),
            Shape::capsule(Vec3::ZERO, Vec3::new(0.0, 0.2, 0.0), 0.1),
        ] {
            let mut w = world(mode);
            add(
                &mut w,
                BodyType::Static,
                Vec3::new(2.0, 1.0, 3.0),
                ground.clone(),
                false,
            );
            let id = add(
                &mut w,
                BodyType::Dynamic,
                Vec3::new(2.2, 5.0, 3.3),
                projectile,
                false,
            );
            w.step(DT);
            assert_eq!(w.continuous_hit_events().len(), 1);
            assert!(w.position(id).y >= 1.09, "tunneled: {:?}", w.position(id));
        }
    }
}
#[test]
fn mesh_stops_fast_convex_projectiles() {
    catches(mesh());
}
#[test]
fn height_field_stops_fast_convex_projectiles() {
    catches(height());
}

#[test]
fn compound_child_transforms_and_event_ids() {
    use regia_phys_core::StateHash;
    for bullet in [false, true] {
        for sensor in [false, true] {
            let mut w = world(Mode::Strict);
            let ground = compound(vec![
                (Shape::cuboid(0.1, 0.1, 0.1), Vec3::new(20.0, 0.0, 0.0)),
                (mesh(), Vec3::new(3.0, 1.0, 0.0)),
            ]);
            add(&mut w, BodyType::Static, Vec3::ZERO, ground, sensor);
            let moving = compound(vec![
                (Shape::sphere(Vec3::ZERO, 0.1), Vec3::new(-20.0, 0.0, 0.0)),
                (Shape::sphere(Vec3::ZERO, 0.1), Vec3::new(3.0, -1.0, 0.0)),
            ]);
            let moving_id = add(&mut w, BodyType::Dynamic, Vec3::new(0.0, 5.0, 0.0), moving, false);
            w.set_bullet(moving_id, bullet);
            w.step(DT);
            if sensor {
                let hits = w.continuous_sensor_hits();
                assert_eq!(hits.len(), 1);
                assert_eq!((hits[0].sensor_shape, hits[0].visitor_shape), (1, 1));
            } else {
                let hits = w.continuous_hit_events();
                assert_eq!(hits.len(), 1);
                assert_eq!((hits[0].target_shape, hits[0].fast_shape), (1, 1));
            }
            let bytes = regia_phys_core::state::snapshot(&w, w.step_count()).expect("compound snapshot");
            let (_, mut restored): (u64, World) =
                regia_phys_core::state::restore(&bytes).expect("restore compound");
            assert_eq!(w.continuous_hit_events(), restored.continuous_hit_events());
            assert_eq!(w.continuous_sensor_hits(), restored.continuous_sensor_hits());
            assert_eq!(w.state_hash(), restored.state_hash());
            for _ in 0..4 {
                w.step(DT);
                restored.step(DT);
                assert_eq!(w.state_hash(), restored.state_hash());
            }
        }
    }
}

#[test]
fn compound_discrete_contacts_respect_filters_and_sensors() {
    for sensor in [false, true] {
        let mut w = world(Mode::Strict);
        add(
            &mut w,
            BodyType::Static,
            Vec3::ZERO,
            compound(vec![(Shape::cuboid(1.0, 1.0, 1.0), Vec3::ZERO)]),
            sensor,
        );
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        );
        if !sensor {
            def.shape.filter = Filter {
                mask_bits: 0,
                ..Filter::default()
            };
        }
        w.create_body(&def).expect("valid CCD fixture");
        w.step(0.0);
        assert_eq!(w.contact_count(), 0);
    }
}

#[test]
fn presolve_veto_checks_every_manifold_point() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut w = world(Mode::Strict);
    add(&mut w, BodyType::Static, Vec3::ZERO, mesh(), false);
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.2, 0.49, 0.3),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    );
    def.shape.enable_pre_solve_events = true;
    w.create_body(&def).expect("valid CCD fixture");
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    w.set_pre_solve(Some(move |_, _, _, _| seen.fetch_add(1, Ordering::Relaxed) == 0));
    w.step(0.0);
    assert_eq!(count.load(Ordering::Relaxed), 2);
    assert_eq!(w.touching_contact_count(), 0);
}

#[test]
fn moving_triangle_sources_are_skipped() {
    use regia_phys_core::ccd::{shape_supports_continuous_sweep, shape_time_of_impact};
    use regia_phys_core::narrow::distance::{Sweep, ToiState};
    let moving = Sweep {
        local_center: Vec3::ZERO,
        c1: Vec3::new(0.0, 1.0, 0.0),
        c2: Vec3::ZERO,
        q1: Quaternion::IDENTITY,
        q2: Quaternion::IDENTITY,
    };
    let stationary = Sweep {
        c1: Vec3::new(0.0, 0.5, 0.0),
        c2: Vec3::new(0.0, 0.5, 0.0),
        ..moving
    };
    for shape in [mesh(), height()] {
        assert!(!shape_supports_continuous_sweep(&shape));
        let out = shape_time_of_impact(&shape, &Shape::sphere(Vec3::ZERO, 0.1), &moving, &stationary, 1.0);
        assert_eq!(out.state, ToiState::Separated);
        for target_speed in [0.0, 1.0] {
            let mut w = world(Mode::Strict);
            let mut target = BodyDef::new(BodyType::Kinematic, Vec3::ZERO, ShapeDef::new(shape.clone()));
            target.linear_velocity = Vec3::new(0.0, target_speed, 0.0);
            w.create_body(&target).expect("valid kinematic target");
            let projectile = add(
                &mut w,
                BodyType::Dynamic,
                Vec3::new(0.2, 4.0, 0.3),
                Shape::sphere(Vec3::ZERO, 0.1),
                false,
            );
            w.step(DT);
            assert!(w.continuous_hit_events().is_empty());
            assert!(w.position(projectile).y < 0.0);
        }
    }
}

#[test]
fn compound_convex_child_rotation_matches_equivalent_direct_shape() {
    use regia_phys_core::ccd::shape_time_of_impact;
    use regia_phys_core::narrow::distance::{Sweep, ToiState};
    let q = Quaternion::from_axis_angle(
        Vec3::Z,
        regia_phys_core::constants::PI * 0.5,
        &regia_phys_core::PinnedLibm,
    );
    let capsule = Shape::capsule(Vec3::new(-0.4, 0.0, 0.0), Vec3::new(0.4, 0.0, 0.0), 0.1);
    let shape = Shape::compound(
        Compound::new(vec![CompoundChild::new(
            capsule,
            Transform::new(Vec3::new(2.0, -1.0, 0.0), q),
        )])
        .expect("valid CCD fixture"),
    );
    let direct = Shape::capsule(
        Vec3::new(2.0, -1.0, 0.0) + q.rotate(Vec3::new(-0.4, 0.0, 0.0)),
        Vec3::new(2.0, -1.0, 0.0) + q.rotate(Vec3::new(0.4, 0.0, 0.0)),
        0.1,
    );
    let a = Sweep {
        local_center: Vec3::ZERO,
        c1: Vec3::ZERO,
        c2: Vec3::ZERO,
        q1: Quaternion::IDENTITY,
        q2: Quaternion::IDENTITY,
    };
    let b = Sweep {
        c1: Vec3::new(0.0, 4.0, 0.0),
        c2: Vec3::new(0.0, -4.0, 0.0),
        ..a
    };
    let ground = mesh();
    let out = shape_time_of_impact(&ground, &shape, &a, &b, 1.0);
    let expected = shape_time_of_impact(&ground, &direct, &a, &b, 1.0);
    assert_eq!(out.state, ToiState::Hit);
    assert!(
        (out.fraction - expected.fraction).abs() < 1e-6,
        "{out:?} vs {expected:?}"
    );
    assert!(out.normal.y > 0.99);
}

#[test]
fn rotated_compound_target_uses_child_frame() {
    let mut w = world(Mode::Strict);
    let q = Quaternion::from_axis_angle(
        Vec3::Z,
        regia_phys_core::constants::PI * 0.5,
        &regia_phys_core::PinnedLibm,
    );
    let target = Shape::compound(
        Compound::new(vec![
            CompoundChild::new(
                Shape::cuboid(0.1, 0.1, 0.1),
                Transform::new(Vec3::new(20.0, 0.0, 0.0), Quaternion::IDENTITY),
            ),
            CompoundChild::new(mesh(), Transform::new(Vec3::new(2.0, 0.0, 0.0), q)),
        ])
        .expect("valid compound"),
    );
    add(&mut w, BodyType::Static, Vec3::ZERO, target, false);
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-4.0, 0.2, 0.3),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
    );
    def.linear_velocity = Vec3::new(500.0, 0.0, 0.0);
    def.is_bullet = true;
    let id = w.create_body(&def).expect("valid body");
    w.step(DT);
    let hits = w.continuous_hit_events();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].target_shape, 1);
    assert!(hits[0].normal.x < -0.99);
    assert!(w.position(id).x < 1.91);
}

#[test]
fn triangle_toi_preserves_front_face_and_centroid_fallback() {
    use regia_phys_core::ccd::shape_time_of_impact;
    use regia_phys_core::narrow::distance::{Sweep, ToiState};
    let a = Sweep {
        local_center: Vec3::ZERO,
        c1: Vec3::ZERO,
        c2: Vec3::ZERO,
        q1: Quaternion::IDENTITY,
        q2: Quaternion::IDENTITY,
    };
    for ground in [mesh(), height()] {
        for end_y in [0.02, 2.0] {
            let back = Sweep {
                c1: Vec3::new(0.2, -2.0, 0.3),
                c2: Vec3::new(0.2, end_y, 0.3),
                ..a
            };
            assert_eq!(
                shape_time_of_impact(&ground, &Shape::sphere(Vec3::ZERO, 0.1), &a, &back, 1.0).state,
                ToiState::Separated
            );
        }
        let overlap = Sweep {
            c1: Vec3::new(0.2, 0.4, 0.3),
            c2: Vec3::new(0.2, -1.0, 0.3),
            ..a
        };
        let out = shape_time_of_impact(&ground, &Shape::cuboid(0.5, 0.5, 0.5), &a, &overlap, 1.0);
        assert_eq!(out.state, ToiState::Hit);
        assert!(out.used_fallback);
        assert!(out.fraction > 0.0 && out.fraction < 1.0);
        assert!(out.normal.is_finite() && out.point.is_finite());
    }
}

#[test]
fn spinning_hull_sweeps_terrain_even_when_its_center_stays_level() {
    use regia_phys_core::ccd::shape_time_of_impact;
    use regia_phys_core::narrow::distance::{Sweep, ToiState};
    let fixed = Sweep {
        local_center: Vec3::ZERO,
        c1: Vec3::ZERO,
        c2: Vec3::ZERO,
        q1: Quaternion::IDENTITY,
        q2: Quaternion::IDENTITY,
    };
    let center = Vec3::new(0.2, 0.4, 0.3);
    let spin = Sweep {
        c1: center,
        c2: center,
        q2: Quaternion::from_axis_angle(Vec3::Z, 0.8, &regia_phys_core::PinnedLibm),
        ..fixed
    };
    let hull = Shape::cuboid(1.0, 0.1, 0.2);
    for ground in [mesh(), height()] {
        let hit = shape_time_of_impact(&ground, &hull, &fixed, &spin, 1.0);
        assert_eq!(hit.state, ToiState::Hit);
        assert!(hit.fraction > 0.0 && hit.fraction < 1.0);
    }
}
