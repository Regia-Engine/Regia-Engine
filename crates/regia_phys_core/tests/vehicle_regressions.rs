// SPDX-License-Identifier: MPL-2.0
//! Vehicle state, contact, tuning, geometry, and body-mutator regressions.

use regia_phys_core::body::{BodyDef, BodyType, Filter, ShapeDef};
use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::{Mat3, Quaternion, Vec3};
use regia_phys_core::vehicle::*;
use regia_phys_core::world::{World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn ground(world: &mut World, friction: f32) {
    let mut shape = ShapeDef::new(Shape::cuboid(400.0, 1.0, 400.0));
    shape.material.friction = friction;
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -1.0, 0.0), shape))
        .expect("valid fixture");
}

#[test]
fn wagon_hash_covers_future_tuning() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world, 0.8);
    let wagon = Wagon::create(&mut world, &WagonDef::default(), &PinnedLibm).expect("valid fixture");
    let mut changed = wagon.clone();
    changed.tuning.draft_gain *= 2.0;
    eprintln!(
        "wagon hashes: before={:016x} after={:016x}",
        wagon.state_hash(),
        changed.state_hash()
    );
    assert_ne!(wagon.state_hash(), changed.state_hash());
}

#[test]
fn track_sync_conserves_momentum_for_unequal_inertias() {
    let mut world = World::new(WorldDef::default());
    let mut vehicle = spawn_sample_tracked(&mut world, Vec3::new(0.0, 10.0, 0.0), Quaternion::IDENTITY, 0x40)
        .expect("valid fixture");
    vehicle.tracks[0].settings.inertia = 2.0;
    vehicle.tracks[1].settings.inertia = 1.0;
    vehicle.tracks[0].angular_velocity = 10.0;
    vehicle.tracks[1].angular_velocity = 0.0;
    vehicle.sync_left_right_tracks(1.0, 1.0);
    let left = vehicle.tracks[0].angular_velocity;
    let right = vehicle.tracks[1].angular_velocity;
    let momentum = 2.0 * left + right;
    eprintln!("track sync: left={left}, right={right}, momentum=20 -> {momentum}");
    assert!((momentum - 20.0).abs() < 1.0e-5);
    assert!((left - right).abs() < 1.0e-5);
    assert!(2.0 * left * left + right * right <= 200.0);
    vehicle.tracks[0].angular_velocity = 10.0;
    vehicle.tracks[1].angular_velocity = 0.0;
    vehicle.sync_left_right_tracks(1.0, -1.0);
    let left = vehicle.tracks[0].angular_velocity;
    let right = vehicle.tracks[1].angular_velocity;
    assert!((left + right).abs() < 1.0e-5);
    // Counter-rotation preserves the signed generalized momentum.
    assert!((2.0 * left - right - 20.0).abs() < 1.0e-5);
}

#[test]
fn wheel_traction_respects_frictionless_ground() {
    fn drive(mu: f32) -> (f32, f32) {
        let mut world = World::new(WorldDef::default());
        ground(&mut world, mu);
        let mut car = spawn_sample_car(
            &mut world,
            Vec3::new(0.0, 0.56, 0.0),
            Quaternion::IDENTITY,
            0x10,
            false,
        )
        .expect("valid fixture");
        for _ in 0..30 {
            car.step(
                &mut world,
                WheeledVehicleInput {
                    brake: 1.0,
                    ..Default::default()
                },
                DT,
                &PinnedLibm,
            );
        }
        let x0 = world.position(car.chassis_id).x;
        for _ in 0..240 {
            car.step(
                &mut world,
                WheeledVehicleInput {
                    forward: 1.0,
                    ..Default::default()
                },
                DT,
                &PinnedLibm,
            );
        }
        (world.position(car.chassis_id).x - x0, car.forward_speed(&world))
    }
    let ice = drive(0.0);
    let road = drive(1.0);
    eprintln!("traction: mu=0 -> {ice:?}; mu=1 -> {road:?}");
    // The symmetric fixture has no horizontal drive force; allow only accumulated f32 roundoff.
    assert!(ice.0.abs() < 1.0e-4, "frictionless ground moves the chassis");
    assert!(
        ice.1.abs() < 1.0e-4,
        "frictionless ground accelerates the chassis"
    );
    assert!(road.0 > 25.0, "road fixture must actually drive");
}

#[test]
fn cylinder_rounding_does_not_shrink_axle_width() {
    let mut world = World::new(WorldDef::default());
    let obstacle = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.05, 0.16),
            ShapeDef::new(Shape::cuboid(1.0, 0.05, 0.01)),
        ))
        .expect("valid fixture");
    let dummy = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(10.0, 10.0, 10.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        ))
        .expect("valid fixture");
    let spec = WheelCastSpec {
        origin: Vec3::new(0.0, 0.45, 0.0),
        direction: -Vec3::Y,
        forward: Vec3::X,
        axle: Vec3::Z,
        radius: 0.35,
        half_width: 0.2,
        max_suspension_length: 0.3,
        filter: Filter::DEFAULT,
        ignore_body: dummy,
    };
    let query = WorldWheelQuery::new(&world);
    for rounding in [0.0, 0.1, 1.0] {
        let tester = VehicleCollisionTester::cylinder(rounding, Vec3::Y, 1.48, &PinnedLibm);
        let hit = tester.collide(&query, &spec, &PinnedLibm);
        eprintln!("width probe: rounding={rounding}, obstacle={obstacle:?}, hit={hit:?}");
        assert!(
            hit.is_some(),
            "outer side of configured wheel width missed support"
        );
        assert_eq!(hit.expect("support").body_id, obstacle);
    }
}

#[test]
fn wheel_tuning_updates_while_contact_persists() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world, 1.0);
    let mut car = spawn_sample_car(
        &mut world,
        Vec3::new(0.0, 0.56, 0.0),
        Quaternion::IDENTITY,
        0x10,
        false,
    )
    .expect("valid fixture");
    car.step(&mut world, WheeledVehicleInput::default(), DT, &PinnedLibm);
    car.wheels[0].def.hertz = 7.0;
    car.wheels[0].def.lateral_friction = 0.0;
    car.step(&mut world, WheeledVehicleInput::default(), DT, &PinnedLibm);
    let joint = car.wheels[0].tire_joint.as_ref().expect("valid fixture");
    eprintln!(
        "wheel tuning: def hertz=7 joint hertz={} def mu=0 joint mu={}",
        joint.hertz, joint.lateral_friction
    );
    assert_eq!(joint.hertz, 7.0);
    assert_eq!(joint.lateral_friction, 0.0);
}

#[test]
fn mass_override_rejects_non_finite_inertia() {
    let mut world = World::new(WorldDef::default());
    let id = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0)),
        ))
        .expect("valid fixture");
    let mass_before = world.mass(id);
    let mut md = Shape::cuboid(1.0, 1.0, 1.0).mass_data(1.0);
    md.mass = 9.0;
    md.inertia = Mat3::diagonal(f32::NAN, 1.0, 1.0);
    world.set_mass_data(id, md);
    eprintln!(
        "invalid inertia: mass before={mass_before}, after={}",
        world.mass(id)
    );
    assert_eq!(world.mass(id), mass_before);
}

#[test]
fn mass_override_preserves_origin_velocity() {
    let mut world = World::new(WorldDef::default());
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0)),
    );
    def.angular_velocity = Vec3::Z;
    let id = world.create_body(&def).expect("valid fixture");
    let before = world.world_point_velocity(id, Vec3::ZERO);
    let mut md = Shape::cuboid(1.0, 1.0, 1.0).mass_data(1.0);
    md.center = Vec3::X;
    world.set_mass_data(id, md);
    let after = world.world_point_velocity(id, Vec3::ZERO);
    eprintln!("origin velocity: before={before:?} after={after:?}");
    assert!((after - before).length() < 1.0e-6);
}

#[test]
fn wheels_wake_dynamic_support_before_applying_reaction() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut shape = ShapeDef::new(Shape::cuboid(10.0, 0.1, 10.0));
    shape.density = 1000.0;
    let platform = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape))
        .expect("valid fixture");
    for _ in 0..180 {
        world.step(DT);
    }
    assert!(!world.is_awake(platform));
    let mut car = spawn_sample_car(
        &mut world,
        Vec3::new(0.0, 0.66, 0.0),
        Quaternion::IDENTITY,
        0x10,
        false,
    )
    .expect("valid fixture");
    car.step(
        &mut world,
        WheeledVehicleInput {
            brake: 1.0,
            ..Default::default()
        },
        DT,
        &PinnedLibm,
    );
    let wheels = car
        .wheels
        .iter()
        .filter(|w| w.ground_id == Some(platform))
        .count();
    let force: f32 = car.wheels.iter().map(|w| w.normal_force).sum();
    eprintln!(
        "support: awake={}, grounded wheels={wheels}, force={force}",
        world.is_awake(platform)
    );
    assert_eq!(wheels, 4);
    assert!(force > 1.0);
    assert!(
        world.is_awake(platform),
        "dynamic support receives no equal/opposite tire reaction"
    );
    let momentum = world.linear_velocity(platform).scale(world.mass(platform))
        + world
            .linear_velocity(car.chassis_id)
            .scale(world.mass(car.chassis_id));
    assert!(
        momentum.length() < 0.1,
        "unbalanced internal reaction: {momentum:?}"
    );
}

#[test]
fn material_override_refreshes_recycled_contact_friction() {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut shape = ShapeDef::new(Shape::cuboid(100.0, 1.0, 100.0));
    shape.material.friction = 1.0;
    let ground = world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -1.0, 0.0), shape))
        .expect("valid fixture");
    let mut shape = ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0));
    shape.material.friction = 1.0;
    let box_id = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, 1.0, 0.0), shape))
        .expect("valid fixture");
    for _ in 0..180 {
        world.step(DT);
    }
    assert!(world.touching_contact_count() > 0);
    let mut material = world.body_material(ground);
    material.friction = 0.0;
    world.set_body_material(ground, material);
    world.set_linear_velocity(box_id, Vec3::X);
    world.step(DT);
    let vx = world.linear_velocity(box_id).x;
    eprintln!("material update: requested mu=0; vx=1 -> {vx}");
    assert!(
        (vx - 1.0).abs() < 1.0e-5,
        "old material still supplies friction to recycled contact"
    );
}

#[test]
fn slope_casts_and_overlap_fallback_preserve_contact_planes() {
    use regia_phys_core::constants::PI;
    use regia_phys_core::det_math::DetMath;
    for angle in [0.0, 20.0 * PI / 180.0] {
        let rotation = quat_from_axis_angle(Vec3::Z, angle, &PinnedLibm);
        let normal = rotation.rotate(Vec3::Y);
        let mut world = World::new(WorldDef::default());
        let mut def = BodyDef::new(
            BodyType::Static,
            normal.scale(-1.0),
            ShapeDef::new(Shape::cuboid(20.0, 1.0, 20.0)),
        );
        def.rotation = rotation;
        let floor = world.create_body(&def).expect("floor");
        let dummy = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(30.0, 30.0, 30.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
            ))
            .expect("dummy");
        for height in [0.5, 0.01] {
            let spec = WheelCastSpec {
                origin: normal.scale(height),
                direction: -normal,
                forward: rotation.rotate(Vec3::X),
                axle: Vec3::Z,
                radius: 0.35,
                half_width: 0.1,
                max_suspension_length: 0.3,
                filter: Filter::DEFAULT,
                ignore_body: dummy,
            };
            for tester in [
                VehicleCollisionTester::ray(Vec3::Y, 80.0 * PI / 180.0, &PinnedLibm),
                VehicleCollisionTester::sphere(0.15, Vec3::Y, 80.0 * PI / 180.0, &PinnedLibm),
                VehicleCollisionTester::cylinder(1.0, Vec3::Y, 80.0 * PI / 180.0, &PinnedLibm),
            ] {
                let hit = tester
                    .collide(&WorldWheelQuery::new(&world), &spec, &PinnedLibm)
                    .expect("ground contact");
                assert_eq!(hit.body_id, floor);
                assert!(hit.point.dot(normal).abs() < 0.012);
                assert!((hit.normal - normal).length() < 0.02);
                let expected = if height > 0.35 { height - 0.35 } else { 0.0 };
                assert!((hit.suspension_length - expected).abs() < 0.02);
                assert!(DetMath::acos(&PinnedLibm, hit.normal.dot(Vec3::Y)) < 0.5);
            }
        }
    }
}

#[test]
fn standalone_constraint_snapshots_restore_hashes() {
    use regia_phys_core::state;
    let mut world = World::new(WorldDef::default());
    let a = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0)),
        ))
        .expect("anchor");
    let b = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::Y,
            ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0)),
        ))
        .expect("body");
    let tire = TireJoint::from_def(&TireJointDef::new(a, b), Quaternion::IDENTITY);
    let bytes = state::snapshot(&tire, 1).expect("tire snapshot");
    let (_, copy): (_, TireJoint) = state::restore(&bytes).expect("tire restore");
    assert_eq!(tire.state_hash(), copy.state_hash());
    let align = AxisAlignJoint::new(a, b, Default::default(), Default::default(), 2.0, 0.5, 100.0);
    let bytes = state::snapshot(&align, 1).expect("alignment snapshot");
    let (_, copy): (_, AxisAlignJoint) = state::restore(&bytes).expect("alignment restore");
    assert_eq!(align.state_hash(), copy.state_hash());
    let motion = MotionLockJoint::new(
        a,
        b,
        Default::default(),
        Default::default(),
        [true, false, true],
        true,
    );
    let bytes = state::snapshot(&motion, 1).expect("motion snapshot");
    let (_, copy): (_, MotionLockJoint) = state::restore(&bytes).expect("motion restore");
    assert_eq!(motion.state_hash(), copy.state_hash());
}

#[test]
fn vehicle_hashes_cover_every_decodable_persistent_byte() {
    use regia_phys_core::state::{DetReader, DetState, DetWriter};
    fn check<T: DetState + StateHash>(value: &T) {
        let mut writer = DetWriter::new();
        value.save(&mut writer);
        let mut bytes = writer.into_bytes().expect("persistent payload");
        let hash = value.state_hash();
        let mut reader = DetReader::new(&bytes, Default::default()).expect("payload reader");
        let restored = T::load(&mut reader).expect("unchanged payload");
        reader.finish().expect("complete payload");
        assert_eq!(restored.state_hash(), hash, "persistent hash round trip");
        for offset in 0..bytes.len() {
            bytes[offset] ^= 1;
            let mut reader = DetReader::new(&bytes, Default::default()).expect("payload reader");
            if let Ok(changed) = T::load(&mut reader)
                && reader.finish().is_ok()
            {
                assert_ne!(
                    changed.state_hash(),
                    hash,
                    "{} ignores persistent payload byte {offset}",
                    core::any::type_name::<T>()
                );
            }
            bytes[offset] ^= 1;
        }
    }
    let mut world = World::new(WorldDef::default());
    ground(&mut world, 0.6);
    let mut wagon = Wagon::create(&mut world, &WagonDef::default(), &PinnedLibm).expect("wagon");
    wagon.step(&mut world, WagonInput::default(), DT, &PinnedLibm);
    check(&wagon);
    let mut car = spawn_sample_car(
        &mut world,
        Vec3::new(10.0, 0.6, 0.0),
        Quaternion::IDENTITY,
        0x40,
        true,
    )
    .expect("car");
    car.step(&mut world, WheeledVehicleInput::default(), DT, &PinnedLibm);
    check(&car);
    let mut tracked = spawn_sample_tracked(&mut world, Vec3::new(20.0, 1.0, 0.0), Quaternion::IDENTITY, 0x80)
        .expect("tracked");
    tracked.step(&mut world, TrackedVehicleInput::default(), DT, &PinnedLibm);
    check(&tracked);
}

#[test]
fn wheel_casts_reject_self_sensors_and_masks_with_stable_ties() {
    let mut world = World::new(WorldDef::default());
    let mut add_floor = |top: f32, category: u64, sensor: bool| {
        let mut shape = ShapeDef::new(Shape::cuboid(2.0, 0.05, 2.0));
        shape.filter.category_bits = category;
        shape.is_sensor = sensor;
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, top - 0.05, 0.0),
                shape,
            ))
            .expect("query fixture")
    };
    let first = add_floor(0.0, 2, false);
    let _tie = add_floor(0.0, 2, false);
    add_floor(0.15, 4, false);
    add_floor(0.3, 2, true);
    let chassis = add_floor(0.4, 2, false);
    let spec = WheelCastSpec {
        origin: Vec3::new(0.0, 0.6, 0.0),
        direction: -Vec3::Y,
        forward: Vec3::X,
        axle: Vec3::Z,
        radius: 0.25,
        half_width: 0.1,
        max_suspension_length: 0.4,
        filter: Filter {
            category_bits: 1,
            mask_bits: 2,
            group_index: 0,
        },
        ignore_body: chassis,
    };
    for tester in [
        VehicleCollisionTester::ray(Vec3::Y, 1.48, &PinnedLibm),
        VehicleCollisionTester::sphere(0.1, Vec3::Y, 1.48, &PinnedLibm),
        VehicleCollisionTester::cylinder(0.1, Vec3::Y, 1.48, &PinnedLibm),
    ] {
        let hit = tester
            .collide(&WorldWheelQuery::new(&world), &spec, &PinnedLibm)
            .expect("valid floor");
        assert_eq!(hit.body_id, first);
        assert!(hit.point.y.abs() < 0.01);
    }
}

#[test]
fn rounded_wheel_crosses_both_curb_edges_without_losing_top_support() {
    let mut world = World::new(WorldDef::default());
    let curb = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 0.05, 0.0),
            ShapeDef::new(Shape::cuboid(0.3, 0.05, 1.0)),
        ))
        .expect("curb");
    let dummy = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(10.0, 10.0, 10.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        ))
        .expect("chassis");
    let tester = VehicleCollisionTester::cylinder(0.1, Vec3::Y, 1.48, &PinnedLibm);
    for index in -6..=6 {
        let x = index as f32 * 0.05;
        let spec = WheelCastSpec {
            origin: Vec3::new(x, 0.6, 0.0),
            direction: -Vec3::Y,
            forward: Vec3::X,
            axle: Vec3::Z,
            radius: 0.35,
            half_width: 0.1,
            max_suspension_length: 0.3,
            filter: Filter::DEFAULT,
            ignore_body: dummy,
        };
        let hit = tester
            .collide(&WorldWheelQuery::new(&world), &spec, &PinnedLibm)
            .expect("top support including both edges");
        assert_eq!(hit.body_id, curb);
        assert!(hit.point.y >= 0.1 - 2.0 * regia_phys_core::constants::LINEAR_SLOP);
        assert!(hit.suspension_length >= 0.15 - 2.0 * regia_phys_core::constants::LINEAR_SLOP);
        assert!(hit.suspension_length <= 0.15 + 2.0 * regia_phys_core::constants::LINEAR_SLOP);
    }
}

#[test]
fn partial_cylinder_prediction_uses_axle_segment_support() {
    let mut world = World::new(WorldDef::default());
    let dummy = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        ))
        .expect("query handle");
    let normal = Vec3::new(0.0, 0.866_025_4, 0.5);
    let spec = WheelCastSpec {
        origin: Vec3::new(0.0, 0.6, 0.0),
        direction: -Vec3::Y,
        forward: Vec3::X,
        axle: Vec3::Z,
        radius: 0.35,
        half_width: 0.2,
        max_suspension_length: 0.3,
        filter: Filter::DEFAULT,
        ignore_body: dummy,
    };
    let tester = VehicleCollisionTester::cylinder(0.1, Vec3::Y, 1.48, &PinnedLibm);
    let mut point = Vec3::ZERO;
    let mut length = 0.0;
    tester.predict_contact_properties(&spec, &mut point, normal, &mut length);
    let rounding = 0.2 * 0.1;
    let support = (0.35 - rounding) * normal.y + (0.2 - rounding) * normal.z + rounding;
    let expected = (spec.origin.dot(normal) - support) / normal.y;
    assert!((length - expected).abs() < 1.0e-6);
    assert!(point.dot(normal).abs() < 1.0e-6);
}

#[test]
fn partial_cylinder_and_tire_joint_share_the_same_lean_geometry() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world, 0.6);
    let mut car = spawn_sample_car(
        &mut world,
        Vec3::new(0.0, 0.56, 0.0),
        Quaternion::IDENTITY,
        0x10,
        false,
    )
    .expect("car");
    car.wheels[0].def.tester = VehicleCollisionTester::cylinder(0.1, Vec3::Y, 1.48, &PinnedLibm);
    car.step(&mut world, WheeledVehicleInput::default(), DT, &PinnedLibm);
    let joint = car.wheels[0].tire_joint.as_ref().expect("contact");
    let normal = Vec3::new(0.0, 0.866_025_4, 0.5);
    let rounding = car.wheels[0].def.half_width * 0.1;
    let expected = (joint.radius - rounding) * normal.y + (joint.half_width - rounding) * normal.z + rounding;
    assert!((joint.contact_radius(normal, Vec3::Z) - expected).abs() < 1.0e-6);
}

#[test]
fn split_surface_grip_and_live_tracked_tuning_reach_persistent_contacts() {
    let mut world = World::new(WorldDef::default());
    for (z, friction) in [(-0.8, 0.0), (0.8, 0.6)] {
        let mut shape = ShapeDef::new(Shape::cuboid(100.0, 1.0, 0.4));
        shape.material.friction = friction;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -1.0, z), shape))
            .expect("split surface");
    }
    let mut car = spawn_sample_car(
        &mut world,
        Vec3::new(0.0, 0.56, 0.0),
        Quaternion::IDENTITY,
        0x10,
        false,
    )
    .expect("car");
    car.step(&mut world, WheeledVehicleInput::default(), DT, &PinnedLibm);
    for wheel in &car.wheels {
        let joint = wheel.tire_joint.as_ref().expect("split surface contact");
        if wheel.def.mount.z < 0.0 {
            assert_eq!(joint.lateral_friction, 0.0);
            assert_eq!(joint.rolling_friction, 0.0);
        } else {
            assert_eq!(joint.lateral_friction, wheel.def.lateral_friction);
            assert_eq!(joint.rolling_friction, wheel.def.rolling_friction);
        }
    }
    let mut tracked_world = World::new(WorldDef::default());
    ground(&mut tracked_world, 0.6);
    let mut tracked = spawn_sample_tracked(
        &mut tracked_world,
        Vec3::new(0.0, 0.88, 0.0),
        Quaternion::IDENTITY,
        0x20,
    )
    .expect("tracked");
    tracked.step(
        &mut tracked_world,
        TrackedVehicleInput::default(),
        DT,
        &PinnedLibm,
    );
    let old_ground = tracked.wheels[0].ground_id.expect("persistent ground");
    tracked.wheels[0].def.hertz = 7.0;
    tracked.wheels[0].def.lateral_friction = 0.0;
    tracked.step(
        &mut tracked_world,
        TrackedVehicleInput::default(),
        DT,
        &PinnedLibm,
    );
    assert_eq!(tracked.wheels[0].ground_id, Some(old_ground));
    let joint = tracked.wheels[0].tire_joint.as_ref().expect("persistent contact");
    assert_eq!(joint.hertz, 7.0);
    assert_eq!(joint.lateral_friction, 0.0);
}

#[test]
fn batch_wakeup_reaches_an_earlier_sleeping_vehicle_on_shared_support() {
    use regia_phys_core::linalg::Transform;
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut shape = ShapeDef::new(Shape::cuboid(20.0, 0.1, 10.0));
    shape.density = 1000.0;
    let platform = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape))
        .expect("platform");
    let sleeping = spawn_sample_car(
        &mut world,
        Vec3::new(-5.0, 10.0, 0.0),
        Quaternion::IDENTITY,
        0x10,
        false,
    )
    .expect("sleeping car");
    for _ in 0..180 {
        world.step(DT);
    }
    assert!(!world.is_awake(platform));
    assert!(!world.is_awake(sleeping.chassis_id));
    world.set_transform(
        sleeping.chassis_id,
        Transform::new(Vec3::new(-5.0, 0.66, 0.0), Quaternion::IDENTITY),
    );
    let awake = spawn_sample_car(
        &mut world,
        Vec3::new(5.0, 0.66, 0.0),
        Quaternion::IDENTITY,
        0x20,
        false,
    )
    .expect("awake car");
    let mut cars = [sleeping, awake];
    step_wheeled_vehicles(&mut world, &mut cars, &[], DT, &PinnedLibm);
    assert!(
        world.is_awake(cars[0].chassis_id),
        "later vehicle wakes the common support after the first pre-step"
    );
    assert!(
        cars.iter()
            .all(|car| car.wheels.iter().all(|wheel| wheel.ground_id == Some(platform)))
    );
    let mut momentum = world.linear_velocity(platform).scale(world.mass(platform));
    for car in &cars {
        momentum += world
            .linear_velocity(car.chassis_id)
            .scale(world.mass(car.chassis_id));
    }
    assert!(momentum.length() < 0.1, "unbalanced batch reaction: {momentum:?}");
}

#[test]
fn externally_connected_vehicle_and_platform_can_sleep_together() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world, 0.6);
    let mut shape = ShapeDef::new(Shape::cuboid(10.0, 0.1, 10.0));
    shape.density = 1000.0;
    let platform = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, 0.1, 0.0), shape))
        .expect("supported platform");
    let mut car = spawn_sample_car(
        &mut world,
        Vec3::new(0.0, 0.76, 0.0),
        Quaternion::IDENTITY,
        0x10,
        false,
    )
    .expect("car");
    car.drivetrain_enabled = false;
    for _ in 0..600 {
        car.step(&mut world, WheeledVehicleInput::default(), DT, &PinnedLibm);
    }
    assert!(
        !world.is_awake(car.chassis_id),
        "vehicle remains awake through support ping-pong"
    );
    assert!(!world.is_awake(platform));
    assert!(car.wheels.iter().all(|wheel| wheel.ground_id == Some(platform)));
}

#[test]
fn gaussian_elimination_handles_pivoting_singular_and_oversized_dimensions() {
    let mut matrix = [0.0, 2.0, 1.0, 1.0];
    let mut rhs = [4.0, 5.0];
    assert!(gaussian_elimination(2, &mut matrix, &mut rhs));
    assert_eq!(rhs, [3.0, 2.0]);
    assert!(!gaussian_elimination(
        2,
        &mut [1.0, 2.0, 2.0, 4.0],
        &mut [3.0, 6.0]
    ));
    assert!(!gaussian_elimination(usize::MAX, &mut [], &mut []));
}

#[test]
fn torque_curve_clamps_endpoints_and_interpolates_knots() {
    let curve = LinearCurve::new(vec![[0.0, 0.8], [0.5, 1.0], [1.0, 0.6]]);
    assert_eq!(curve.get_value(-1.0), 0.8);
    assert_eq!(curve.get_value(0.5), 1.0);
    assert_eq!(curve.get_value(0.25), 0.9);
    assert_eq!(curve.get_value(2.0), 0.6);
}

#[test]
fn anti_roll_bar_reacts_against_a_free_dynamic_platform() {
    for enabled in [false, true] {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            enable_sleep: false,
            substeps: 1,
            ..WorldDef::default()
        });
        let platform = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::ZERO,
                ShapeDef::new(Shape::cuboid(10.0, 0.1, 10.0)),
            ))
            .expect("valid platform");
        let mut car = spawn_sample_car(
            &mut world,
            Vec3::new(0.0, 0.66, 0.0),
            Quaternion::from_axis_angle(Vec3::X, 0.08, &PinnedLibm),
            0x10,
            false,
        )
        .expect("valid car");
        for (id, mass, inertia) in [(platform, 10000.0, 10000.0), (car.chassis_id, 1000.0, 1000.0)] {
            let mut data = world.body_shape(id).mass_data(1.0);
            data.mass = mass;
            data.center = Vec3::ZERO;
            data.inertia = Mat3::diagonal(inertia, inertia, inertia);
            world.set_mass_data(id, data);
        }
        for wheel in &mut car.wheels {
            wheel.def.lateral_friction = 0.0;
            wheel.def.rolling_friction = 0.0;
            wheel.def.rolling_resistance = 0.0;
            wheel.def.force_height = 0.0;
        }
        for bar in &mut car.anti_roll_bars {
            bar.stiffness = if enabled { 30000.0 } else { 0.0 };
        }
        car.step(&mut world, WheeledVehicleInput::default(), DT, &PinnedLibm);
        assert!(car.wheels.iter().all(|w| w.ground_id == Some(platform)));
        if enabled {
            assert!(car.anti_roll_bars.iter().any(|bar| bar.impulse.abs() > 1.0e-3));
        }
        let mut angular_momentum = Vec3::ZERO;
        for (id, inertia) in [(platform, 10000.0), (car.chassis_id, 1000.0)] {
            let linear_momentum = world.linear_velocity(id).scale(world.mass(id));
            angular_momentum +=
                world.center_of_mass(id).cross(linear_momentum) + world.angular_velocity(id).scale(inertia);
        }
        eprintln!("free-support anti-roll: enabled={enabled}, angular momentum={angular_momentum:?}");
        assert!(
            angular_momentum.length() < 1.0e-2,
            "unbalanced anti-roll angular reaction: {angular_momentum:?}"
        );
    }
}
