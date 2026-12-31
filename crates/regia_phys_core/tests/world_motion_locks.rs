// SPDX-License-Identifier: MPL-2.0
//! Per-axis motion locks, body user data, the contact recycling distance, and the version-4
//! `WCMP` snapshot section that carries them (ADR-14728).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::constants::CONTACT_RECYCLE_DISTANCE;
use regia_phys_core::linalg::Transform;
use regia_phys_core::state::{self, DetReadLimits, DetStateError};
use regia_phys_core::world_snapshot::{
    MIN_WORLD_SNAPSHOT_VERSION, OPTIONAL_SECTION_TAGS, RecordedWorld, TAG_ARTICULATIONS, TAG_CCD,
    TAG_DISPLACEMENT, TAG_DOMINANCE, TAG_EVENTS, TAG_JOINTS, TAG_PLANAR, TAG_QUERY_GEOMETRY, TAG_SCHEDULE,
    TAG_SENSORS, TAG_SLEEP_MASS, TAG_WORLD_COMPLETE, WORLD_SNAPSHOT_VERSION, WorldCapture, parse_sections,
    upgrade_world_snapshot,
};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, MotionLocks, Quaternion, Shape, ShapeDef, StateHash, Vec3, World,
    WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Ground plane plus a dynamic box resting above it and a free sphere off to the side.
fn scene() -> (World, BodyId, BodyId) {
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let cube = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 2.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .unwrap();
    let ball = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(4.0, 3.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .unwrap();
    (world, cube, ball)
}

fn tags_of(world: &World) -> Vec<[u8; 4]> {
    let body = state::to_bytes(world).unwrap();
    let (version, sections) = parse_sections(&body).unwrap();
    assert_eq!(version, WORLD_SNAPSHOT_VERSION);
    sections.iter().map(|s| s.tag).collect()
}

#[test]
fn locked_linear_axis_holds_the_body_against_gravity() {
    let (mut world, cube, _) = scene();
    let locks = MotionLocks {
        linear_y: true,
        ..MotionLocks::NONE
    };
    world.set_motion_locks(cube, locks);
    assert_eq!(world.motion_locks(cube), locks);
    world.set_linear_velocity(cube, Vec3::new(1.0, 5.0, 0.0));
    let y0 = world.position(cube).y;
    for _ in 0..60 {
        world.step(DT);
    }
    // Gravity and the commanded vertical speed never move the locked axis; the free axis moves.
    assert_eq!(world.position(cube).y.to_bits(), y0.to_bits());
    assert_eq!(world.linear_velocity(cube).y, 0.0);
    assert!(world.position(cube).x > 0.5);
    world.validate().unwrap();
}

#[test]
fn continuous_time_of_impact_keeps_a_locked_axis_at_rest() {
    // A fast sphere with its vertical axis locked hits a thin wall part-way through the step; the
    // time-of-impact rewind removes the gravity of the lost time, which must not reach the locked axis.
    let mut world = World::new(WorldDef {
        max_linear_speed: 1000.0,
        ..WorldDef::default()
    });
    assert!(world.def().gravity.y < 0.0);
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.05, 10.0, 10.0)),
        ))
        .unwrap();
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-4.0, 0.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
    );
    def.linear_velocity = Vec3::new(300.0, 0.0, 0.0);
    let id = world.create_body(&def).unwrap();
    world.set_motion_locks(
        id,
        MotionLocks {
            linear_y: true,
            ..MotionLocks::NONE
        },
    );
    world.step(DT);
    assert!(world.position(id).x < 0.0, "the wall stops the sphere");
    assert!(
        !world.continuous_hit_events().is_empty(),
        "the step took the time-of-impact path"
    );
    assert_eq!(world.linear_velocity(id).y, 0.0);
    assert_eq!(world.position(id).y, 0.0);
}

#[test]
fn fixed_rotation_keeps_orientation_and_zeroes_spin() {
    let (mut world, cube, _) = scene();
    world.set_motion_locks(cube, MotionLocks::FIXED_ROTATION);
    let q0 = world.rotation(cube);
    world.set_angular_velocity(cube, Vec3::new(3.0, -2.0, 1.0));
    for _ in 0..120 {
        world.step(DT);
    }
    let q = world.rotation(cube);
    assert_eq!(
        [q.v.x, q.v.y, q.v.z, q.s].map(f32::to_bits),
        [q0.v.x, q0.v.y, q0.v.z, q0.s].map(f32::to_bits)
    );
    assert_eq!(world.angular_velocity(cube), Vec3::ZERO);
    // The box still falls and lands on the ground.
    assert!(world.position(cube).y < 0.6);
}

#[test]
fn setting_locks_masks_current_velocity_and_wakes() {
    let (mut world, cube, _) = scene();
    for _ in 0..240 {
        world.step(DT);
    }
    world.set_linear_velocity(cube, Vec3::new(2.0, 0.0, 3.0));
    let locks = MotionLocks {
        linear_x: true,
        ..MotionLocks::NONE
    };
    world.set_motion_locks(cube, locks);
    let v = world.linear_velocity(cube);
    assert_eq!(v.x, 0.0);
    assert_eq!(v.z, 3.0);
    // Clearing restores free motion; dead ids are ignored.
    world.set_motion_locks(cube, MotionLocks::NONE);
    assert!(world.motion_locks(cube).is_empty());
    assert!(world.destroy_body(cube));
    world.set_motion_locks(cube, locks);
    assert_eq!(world.motion_locks(cube), MotionLocks::NONE);
}

#[test]
fn velocity_writes_never_reach_a_locked_axis() {
    let (mut world, cube, _) = scene();
    world.set_motion_locks(
        cube,
        MotionLocks {
            linear_y: true,
            angular_x: true,
            ..MotionLocks::NONE
        },
    );
    world.set_linear_velocity(cube, Vec3::new(1.0, 5.0, 2.0));
    assert_eq!(world.linear_velocity(cube), Vec3::new(1.0, 0.0, 2.0));
    world.add_linear_velocity(cube, Vec3::new(0.0, 3.0, 0.0));
    assert_eq!(world.linear_velocity(cube), Vec3::new(1.0, 0.0, 2.0));
    world.apply_linear_impulse(cube, Vec3::new(0.0, 4.0, 0.0));
    assert_eq!(world.linear_velocity(cube), Vec3::new(1.0, 0.0, 2.0));
    world.set_angular_velocity(cube, Vec3::new(7.0, 1.0, 0.5));
    assert_eq!(world.angular_velocity(cube), Vec3::new(0.0, 1.0, 0.5));

    // A target transform that rises and rolls about x leaves those components at zero too.
    let target = Transform::new(
        world.position(cube) + Vec3::new(0.5, 1.0, 0.0),
        // 0.3 rad about x.
        Quaternion::new(Vec3::new(0.149_438_13, 0.0, 0.0), 0.988_771_1),
    );
    world.set_target_transform(cube, target, DT, true);
    assert_eq!(world.linear_velocity(cube).y, 0.0);
    assert_eq!(world.angular_velocity(cube).x, 0.0);
    assert!(world.linear_velocity(cube).x > 0.0);
}

#[test]
fn user_data_round_trips_and_ignores_dead_ids() {
    let (mut world, cube, ball) = scene();
    assert_eq!(world.user_data(cube), 0);
    world.set_user_data(cube, 0xdead_beef_0042);
    assert_eq!(world.user_data(cube), 0xdead_beef_0042);
    assert_eq!(world.user_data(ball), 0);
    assert!(world.destroy_body(ball));
    world.set_user_data(ball, 7);
    assert_eq!(world.user_data(ball), 0);
}

#[test]
fn contact_recycle_distance_setter_clamps_and_ignores_non_finite() {
    let (mut world, _, _) = scene();
    assert_eq!(world.contact_recycle_distance(), CONTACT_RECYCLE_DISTANCE);
    world.set_contact_recycle_distance(-1.0);
    assert_eq!(world.contact_recycle_distance(), 0.0);
    world.set_contact_recycle_distance(f32::NAN);
    assert_eq!(world.contact_recycle_distance(), 0.0);
    world.set_contact_recycle_distance(f32::INFINITY);
    assert_eq!(world.contact_recycle_distance(), 0.0);
    world.set_contact_recycle_distance(0.02);
    assert_eq!(world.contact_recycle_distance(), 0.02);
}

#[test]
fn any_recycle_distance_the_setter_keeps_survives_a_snapshot() {
    // Every finite input, however large, leaves a distance the snapshot loader accepts.
    for input in [2.0e9, f32::MAX] {
        let (mut world, _, _) = scene();
        world.set_contact_recycle_distance(input);
        let kept = world.contact_recycle_distance();
        assert!(kept.is_finite() && kept >= 0.0, "kept {kept} for {input}");
        world.step(DT);
        let bytes = world.save_snapshot().unwrap();
        let (_, restored): (u64, World) = state::restore(&bytes).unwrap();
        assert_eq!(restored.contact_recycle_distance().to_bits(), kept.to_bits());
        assert_eq!(restored.state_hash(), world.state_hash());
    }
}

#[test]
fn recycling_off_still_settles_the_scene() {
    let (mut on, cube_on, _) = scene();
    let (mut off, cube_off, _) = scene();
    off.set_contact_recycle_distance(0.0);
    for _ in 0..180 {
        on.step(DT);
        off.step(DT);
    }
    // Both rest on the ground; the narrow phase runs every step with recycling off.
    for (w, id) in [(&on, cube_on), (&off, cube_off)] {
        let y = w.position(id).y;
        assert!((0.45..0.56).contains(&y), "resting height {y}");
        w.validate().unwrap();
    }
}

#[test]
fn default_world_has_no_world_complete_section_and_keeps_its_hash() {
    let (mut world, cube, _) = scene();
    for _ in 0..10 {
        world.step(DT);
    }
    let h0 = world.state_hash();
    assert!(!tags_of(&world).contains(&TAG_WORLD_COMPLETE));
    // Writing defaults explicitly changes nothing.
    world.set_user_data(cube, 0);
    world.set_motion_locks(cube, MotionLocks::NONE);
    world.set_contact_recycle_distance(CONTACT_RECYCLE_DISTANCE);
    assert_eq!(world.state_hash(), h0);
    assert!(!tags_of(&world).contains(&TAG_WORLD_COMPLETE));
}

#[test]
fn world_complete_state_round_trips_through_a_snapshot() {
    let (mut world, cube, ball) = scene();
    let h_default = world.state_hash();
    world.set_motion_locks(cube, MotionLocks::FIXED_ROTATION);
    world.set_user_data(ball, 99);
    world.set_contact_recycle_distance(0.03);
    assert_ne!(world.state_hash(), h_default);
    for _ in 0..30 {
        world.step(DT);
    }
    assert_eq!(*tags_of(&world).last().unwrap(), TAG_WORLD_COMPLETE);

    let bytes = world.save_snapshot().unwrap();
    let (tick, mut restored): (u64, World) = state::restore(&bytes).unwrap();
    assert_eq!(tick, 30);
    assert_eq!(restored.state_hash(), world.state_hash());
    assert_eq!(restored.motion_locks(cube), MotionLocks::FIXED_ROTATION);
    assert_eq!(restored.user_data(ball), 99);
    assert_eq!(restored.contact_recycle_distance(), 0.03);
    restored.validate().unwrap();
    for _ in 0..30 {
        world.step(DT);
        restored.step(DT);
        assert_eq!(restored.state_hash(), world.state_hash());
    }
    assert_eq!(restored.save_snapshot().unwrap(), world.save_snapshot().unwrap());
}

#[test]
fn each_world_complete_field_moves_the_hash() {
    let (base, cube, _) = scene();
    let h = base.state_hash();
    let mut a = base.clone();
    a.set_user_data(cube, 1);
    let mut b = base.clone();
    b.set_motion_locks(
        cube,
        MotionLocks {
            angular_z: true,
            ..MotionLocks::NONE
        },
    );
    let mut c = base.clone();
    c.set_contact_recycle_distance(0.0);
    let hashes = [h, a.state_hash(), b.state_hash(), c.state_hash()];
    for i in 0..hashes.len() {
        for j in i + 1..hashes.len() {
            assert_ne!(hashes[i], hashes[j], "hash {i} equals hash {j}");
        }
    }
}

#[test]
fn older_versions_are_refused_and_world_complete_needs_no_version_word() {
    let (mut world, cube, _) = scene();
    for _ in 0..5 {
        world.step(DT);
    }
    // Version 4 changed the mesh contact cache and height-grid layouts (ADR-14729), so the oldest
    // accepted body is the current one; a WCMP section is an optional version-4 section.
    assert_eq!(MIN_WORLD_SNAPSHOT_VERSION, WORLD_SNAPSHOT_VERSION);
    world.set_user_data(cube, 5);
    let current = state::to_bytes(&world).unwrap();
    assert_eq!(parse_sections(&current).unwrap().0, WORLD_SNAPSHOT_VERSION);
    let loaded: World = state::from_bytes(&current, DetReadLimits::DEFAULT).unwrap();
    assert_eq!(loaded.state_hash(), world.state_hash());
    assert_eq!(loaded.user_data(cube), 5);

    // Older versions and versions past this build stay refused.
    for bad in [2u32, 3, 4, WORLD_SNAPSHOT_VERSION + 1] {
        let mut b = current.clone();
        b[0..4].copy_from_slice(&bad.to_le_bytes());
        assert!(matches!(
            state::from_bytes::<World>(&b, DetReadLimits::DEFAULT),
            Err(DetStateError::BadVersion { found, expected: WORLD_SNAPSHOT_VERSION }) if found == bad
        ));
    }
}

#[test]
fn world_complete_section_with_only_defaults_or_bad_values_is_refused() {
    let (mut world, cube, _) = scene();
    world.set_user_data(cube, 1);
    let body = state::to_bytes(&world).unwrap();
    let (_, sections) = parse_sections(&body).unwrap();
    let wcmp = sections.iter().find(|s| s.tag == TAG_WORLD_COMPLETE).unwrap();
    // Payload: f32 distance, then per body a lock byte and a u64 user data.
    let user_data_at = wcmp.payload_offset + 4 + 9 * cube.index() + 1;

    let mut zeroed = body.clone();
    zeroed[user_data_at..user_data_at + 8].copy_from_slice(&0u64.to_le_bytes());
    assert!(state::from_bytes::<World>(&zeroed, DetReadLimits::DEFAULT).is_err());

    let mut bad_bits = body.clone();
    bad_bits[user_data_at - 1] = 0x40;
    assert!(state::from_bytes::<World>(&bad_bits, DetReadLimits::DEFAULT).is_err());

    for bad in [f32::NAN, -1.0, f32::INFINITY, 2.0e9] {
        let mut b = body.clone();
        b[wcmp.payload_offset..wcmp.payload_offset + 4].copy_from_slice(&bad.to_le_bytes());
        assert!(
            state::from_bytes::<World>(&b, DetReadLimits::DEFAULT).is_err(),
            "distance {bad} accepted"
        );
    }
}

#[test]
fn world_complete_follows_sensors_and_precedes_query_geometry() {
    // WCMP follows the event and sensor sections, so worlds without it keep their section layout.
    // QGEO is appended after WCMP, SLMS after QGEO, DOMN after SLMS, PLNR after DOMN, and ARTC after
    // PLNR: the order is the canonical wire order.
    assert_eq!(
        OPTIONAL_SECTION_TAGS,
        [
            TAG_DISPLACEMENT,
            TAG_CCD,
            TAG_JOINTS,
            TAG_SCHEDULE,
            TAG_EVENTS,
            TAG_SENSORS,
            TAG_WORLD_COMPLETE,
            TAG_QUERY_GEOMETRY,
            TAG_SLEEP_MASS,
            TAG_DOMINANCE,
            TAG_PLANAR,
            TAG_ARTICULATIONS,
        ]
    );
}

#[test]
fn upgrade_passes_current_frames_through_and_refuses_garbage() {
    let (world, _, _) = scene();
    let bytes = world.save_snapshot().unwrap();
    assert_eq!(upgrade_world_snapshot(&bytes).unwrap(), bytes);
    let mut damaged = bytes.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    assert!(upgrade_world_snapshot(&damaged).is_err());
    assert!(upgrade_world_snapshot(b"not a snapshot").is_err());
}

#[test]
fn recorded_world_complete_commands_replay_to_identical_hashes() {
    let (world, cube, ball) = scene();
    let mut rec = RecordedWorld::start(world).unwrap();
    rec.set_motion_locks(
        cube,
        MotionLocks {
            linear_z: true,
            angular_x: true,
            ..MotionLocks::NONE
        },
    )
    .unwrap();
    rec.set_user_data(ball, 1234).unwrap();
    rec.set_contact_recycle_distance(0.0).unwrap();
    for i in 0..40 {
        rec.step(DT).unwrap();
        if i % 10 == 9 {
            rec.checkpoint();
        }
    }
    let final_hash = rec.world().state_hash();
    let capture = rec.into_capture();
    let bytes = state::to_bytes(&capture).unwrap();
    let loaded: WorldCapture = state::from_bytes(&bytes, DetReadLimits::DEFAULT).unwrap();
    assert_eq!(loaded, capture);
    let replayed = loaded.replay(Mode::Strict).unwrap();
    assert_eq!(replayed.state_hash(), final_hash);
    assert_eq!(replayed.user_data(ball), 1234);
    assert_eq!(replayed.contact_recycle_distance(), 0.0);
}

#[test]
fn full_motion_lock_holds_infinite_mass_for_joints_and_anchor_projection() {
    use regia_phys_core::joint::{JointDef, SixDofAxis, SixDofJointDef};

    let mut world = World::new(WorldDef::default());
    // Light foot (small box) locked on all axes, joined to a much heavier body pulled by gravity.
    let foot = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 1.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.05, 0.05, 0.05)),
        ))
        .unwrap();
    let heavy = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 1.5, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .unwrap();
    world.set_motion_locks(foot, MotionLocks::ALL);
    let mut def = SixDofJointDef {
        base: JointDef {
            local_frame_a: Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
            local_frame_b: Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            collide_connected: false,
            ..Default::default()
        },
        ..Default::default()
    };
    def.make_fixed_axis(SixDofAxis::TranslationX);
    def.make_fixed_axis(SixDofAxis::TranslationY);
    def.make_fixed_axis(SixDofAxis::TranslationZ);
    world.create_six_dof_joint(foot, heavy, &def).unwrap();

    for _ in 0..30 {
        world.step(DT);
        world.project_locked_anchors(4);
    }
    assert_eq!(world.position(foot), Vec3::new(0.0, 1.0, 0.0));
    assert_eq!(world.linear_velocity(foot), Vec3::ZERO);
    assert!(
        (world.position(heavy).y - 1.5).abs() < 0.01,
        "heavy body stays anchored to the locked foot: {:?}",
        world.position(heavy)
    );
}
