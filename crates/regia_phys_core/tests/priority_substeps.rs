// SPDX-License-Identifier: MPL-2.0
//! Color-band and island-resolution acceptance (ADR-14396).

use regia_phys_core::float::det_max;
use regia_phys_core::joint::{DistanceJointDef, JointDef, JointId};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::ragdoll::{Ragdoll, RagdollSettings};
use regia_phys_core::solver::schedule::{JointSchedule, SubstepMultiplier};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn ground(world: &mut World) -> BodyId {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("ground")
}

fn stack(world: &mut World, x: f32, count: usize) -> Vec<BodyId> {
    (0..count)
        .map(|i| {
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(x, 0.5 + i as f32 * 0.999 - 0.001, 0.0),
                    ShapeDef::new(Shape::Hull(Hull::make_cube(0.5))),
                ))
                .expect("box")
        })
        .collect()
}

fn body_bits(world: &World, ids: &[BodyId]) -> Vec<u32> {
    ids.iter()
        .flat_map(|&id| {
            let p = world.position(id);
            let q = world.rotation(id);
            let v = world.linear_velocity(id);
            let w = world.angular_velocity(id);
            [
                p.x, p.y, p.z, q.v.x, q.v.y, q.v.z, q.s, v.x, v.y, v.z, w.x, w.y, w.z,
            ]
            .map(f32::to_bits)
        })
        .collect()
}

#[test]
fn twenty_box_static_contacts_use_higher_colors() {
    let mut world = World::new(WorldDef::default());
    let floor = ground(&mut world);
    let boxes = stack(&mut world, 0.0, 20);
    world.step(0.0);
    let static_colors: Vec<_> = boxes
        .iter()
        .flat_map(|&b| world.contact_colors(floor, b))
        .collect();
    let dynamic_colors: Vec<_> = boxes
        .windows(2)
        .flat_map(|p| world.contact_colors(p[0], p[1]))
        .collect();
    assert!(!static_colors.is_empty() && !dynamic_colors.is_empty());
    assert!(static_colors.iter().all(|s| dynamic_colors.iter().all(|d| s > d)));
    world.validate().expect("valid graph");
}

fn chain(multiplier: SubstepMultiplier) -> (World, Vec<BodyId>, Vec<JointId>) {
    chain_with_mode(multiplier, Mode::Strict)
}

fn chain_with_mode(multiplier: SubstepMultiplier, mode: Mode) -> (World, Vec<BodyId>, Vec<JointId>) {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let anchor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 45.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        ))
        .expect("anchor");
    let mut ids = vec![anchor];
    let mut joints = Vec::new();
    for i in 0..40 {
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 44.0 - i as f32, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        );
        def.shape.density = if i == 39 { 100.0 } else { 1.0 };
        let body = world.create_body(&def).expect("chain body");
        let joint = world
            .create_distance_joint(
                *ids.last().expect("predecessor"),
                body,
                &DistanceJointDef {
                    base: JointDef {
                        constraint_hertz: 240.0,
                        ..JointDef::default()
                    },
                    length: 1.0,
                    ..DistanceJointDef::default()
                },
            )
            .expect("chain joint");
        ids.push(body);
        joints.push(joint);
    }
    world
        .set_joint_schedule(
            joints[39],
            JointSchedule {
                multiplier,
                ..JointSchedule::default()
            },
        )
        .expect("schedule");
    (world, ids, joints)
}

#[test]
fn chain_40_mass_ratio_100_stretch_at_1_2_4() {
    let mut measured = Vec::new();
    for multiplier in [
        SubstepMultiplier::One,
        SubstepMultiplier::Two,
        SubstepMultiplier::Four,
    ] {
        let (mut world, ids, _) = chain(multiplier);
        let mut max_total = 0.0_f32;
        let mut max_link = 0.0_f32;
        for _ in 0..600 {
            world.step(DT);
            let lengths: Vec<_> = ids
                .windows(2)
                .map(|p| (world.position(p[1]) - world.position(p[0])).length())
                .collect();
            max_total = det_max(max_total, det_max(lengths.iter().sum::<f32>() / 40.0 - 1.0, 0.0));
            for length in lengths {
                max_link = det_max(max_link, det_max(length - 1.0, 0.0));
            }
        }
        println!(
            "chain multiplier={multiplier:?}: peak total stretch={}%, peak link stretch={}%",
            100.0 * max_total,
            100.0 * max_link
        );
        measured.push(max_total);
        world.validate().expect("chain invariants");
    }
    assert!(
        measured[2] < 0.01,
        "4x chain stretch {}% needs explicit cleanup decision",
        100.0 * measured[2]
    );
}

fn ragdoll_scene(multiplier: SubstepMultiplier, touching: bool) -> (World, Vec<BodyId>, Ragdoll) {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    ground(&mut world);
    let boxes = stack(&mut world, 0.0, 4);
    let settings = RagdollSettings::humanoid(
        Vec3::new(if touching { 0.6 } else { 5.0 }, 0.0, 0.0),
        RagdollSettings::RAGDOLL_PROFILE,
    );
    let ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");
    world
        .set_body_substep_multiplier(ragdoll.body_id(0), multiplier)
        .expect("body schedule");
    world.set_linear_velocity(ragdoll.body_id(3), Vec3::new(0.0, 0.0, 20.0));
    (world, boxes, ragdoll)
}

#[test]
fn disconnected_ragdoll_substeps_preserve_stack_bits_and_improve_limits() {
    let (mut normal, boxes, ragdoll) = ragdoll_scene(SubstepMultiplier::One, false);
    let (mut extra, extra_boxes, extra_ragdoll) = ragdoll_scene(SubstepMultiplier::Four, false);
    let mut excess = [0.0_f32; 2];
    for step in 0..180 {
        normal.step(DT);
        extra.step(DT);
        assert_eq!(
            body_bits(&normal, &boxes),
            body_bits(&extra, &extra_boxes),
            "stack changed at {step}"
        );
        for (i, (world, r)) in [(&normal, &ragdoll), (&extra, &extra_ragdoll)]
            .into_iter()
            .enumerate()
        {
            for &joint in r.joint_ids().iter().flatten() {
                let (s, t) = world
                    .swing_twist_limit_excess(joint, &regia_phys_core::PinnedLibm)
                    .expect("limit");
                excess[i] = det_max(excess[i], det_max(s, t));
            }
        }
    }
    println!(
        "ragdoll peak limit excess: 1x={} rad, 4x={} rad; disconnected stack hash={:#018x}",
        excess[0],
        excess[1],
        body_bits(&normal, &boxes).state_hash()
    );
    assert!(
        excess[1] < excess[0],
        "extra substeps must improve limits: {excess:?}"
    );
}

#[test]
fn touching_ragdoll_promotes_stack_to_one_island() {
    let (mut normal, boxes, _) = ragdoll_scene(SubstepMultiplier::One, true);
    let (mut extra, extra_boxes, ragdoll) = ragdoll_scene(SubstepMultiplier::Four, true);
    normal.step(DT);
    extra.step(DT);
    assert_eq!(
        extra
            .island_substep_multiplier(extra_boxes[0])
            .expect("stack island"),
        SubstepMultiplier::Four
    );
    assert_eq!(
        extra
            .island_substep_multiplier(ragdoll.body_id(0))
            .expect("ragdoll island"),
        SubstepMultiplier::Four
    );
    assert_ne!(body_bits(&normal, &boxes), body_bits(&extra, &extra_boxes));
}

#[test]
fn priority_bands_are_disjoint_and_scheduling_round_trips() {
    let (mut world, ids, joints) = chain(SubstepMultiplier::Two);
    for (i, &joint) in joints.iter().enumerate() {
        world
            .set_joint_schedule(
                joint,
                JointSchedule {
                    priority: (i % 4) as u8,
                    multiplier: SubstepMultiplier::Two,
                },
            )
            .expect("priority");
    }
    world.step(DT);
    for pair in joints.windows(4).step_by(4) {
        let colors: Vec<_> = pair
            .iter()
            .map(|&j| world.joint_color(j).expect("joint").expect("awake color"))
            .collect();
        assert!(colors.windows(2).all(|c| c[0] < c[1]), "bands {colors:?}");
    }
    let bytes = snapshot(&world, 7).expect("save");
    let (_, mut resumed): (u64, World) = restore(&bytes).expect("restore");
    assert_eq!(world.state_hash(), resumed.state_hash());
    assert_eq!(
        resumed.island_substep_multiplier(ids[1]).expect("island"),
        SubstepMultiplier::Two
    );
    for _ in 0..30 {
        world.step(DT);
        resumed.step(DT);
        assert_eq!(world.state_hash(), resumed.state_hash());
    }
    world.validate().expect("band graph");
}

#[test]
fn default_schedule_and_single_priority_keep_layout_and_fast_bits() {
    let (mut strict, ids, joints) = chain(SubstepMultiplier::One);
    let (mut fast, _, _) = chain_with_mode(SubstepMultiplier::One, Mode::Fast);
    let (mut band, _, _) = chain(SubstepMultiplier::One);
    let original = strict.state_hash();
    for &j in &joints {
        strict
            .set_joint_schedule(j, JointSchedule::default())
            .expect("default");
        band.set_joint_schedule(
            j,
            JointSchedule {
                priority: 3,
                ..JointSchedule::default()
            },
        )
        .expect("single class");
    }
    assert_eq!(original, strict.state_hash(), "explicit defaults change nothing");
    for _ in 0..60 {
        strict.step(DT);
        fast.step(DT);
        band.step(DT);
        assert_eq!(strict.state_hash(), fast.state_hash());
        assert_eq!(body_bits(&strict, &ids), body_bits(&band, &ids));
        for &j in &joints {
            assert_eq!(strict.joint_color(j), band.joint_color(j));
        }
    }
}

#[test]
fn invalid_schedule_is_atomic_and_destroyed_joint_does_not_leak_override() {
    let (mut world, ids, joints) = chain(SubstepMultiplier::One);
    let before = world.state_hash();
    assert!(
        world
            .set_joint_schedule(
                joints[0],
                JointSchedule {
                    priority: 4,
                    ..JointSchedule::default()
                }
            )
            .is_err()
    );
    assert!(
        world
            .set_body_substep_multiplier(ids[0], SubstepMultiplier::Four)
            .is_err()
    );
    assert!(world.set_contact_priority(ids[1], ids[1], 1).is_err());
    assert_eq!(before, world.state_hash());
    world
        .set_joint_schedule(
            joints[39],
            JointSchedule {
                priority: 3,
                multiplier: SubstepMultiplier::Four,
            },
        )
        .expect("schedule");
    assert_ne!(before, world.state_hash());
    world.destroy_joint(joints[39]).expect("destroy");
    let replacement = world
        .create_distance_joint(ids[39], ids[40], &DistanceJointDef::default())
        .expect("replacement");
    assert_eq!(replacement, joints[39]);
    assert_eq!(
        world.joint_schedule(replacement).expect("new schedule"),
        JointSchedule::default()
    );
    world.step(DT);
    assert_eq!(
        world.island_substep_multiplier(ids[1]).expect("island"),
        SubstepMultiplier::One
    );
}

#[test]
fn disabled_joint_does_not_raise_island_substeps() {
    let (mut world, ids, joints) = chain(SubstepMultiplier::Four);
    world.set_joint_enabled(joints[39], false).expect("disable");
    assert_eq!(
        world.island_substep_multiplier(ids[1]).expect("island"),
        SubstepMultiplier::One
    );
    world.set_joint_enabled(joints[39], true).expect("enable");
    assert_eq!(
        world.island_substep_multiplier(ids[1]).expect("island"),
        SubstepMultiplier::Four
    );
}

#[test]
fn overflow_priority_changes_shared_body_solve_and_replays() {
    let (mut a, ids, joints) = chain(SubstepMultiplier::One);
    let (mut b, _, _) = chain(SubstepMultiplier::One);
    for (i, &j) in joints.iter().enumerate() {
        a.set_joint_schedule(
            j,
            JointSchedule {
                priority: (i % 4) as u8,
                ..JointSchedule::default()
            },
        )
        .expect("forward");
        b.set_joint_schedule(
            j,
            JointSchedule {
                priority: (3 - i % 4) as u8,
                ..JointSchedule::default()
            },
        )
        .expect("reverse");
    }
    for (world, priority) in [(&mut a, 1), (&mut b, 2)] {
        for i in 1..30 {
            let j = world
                .create_distance_joint(
                    ids[1],
                    ids[i + 1],
                    &DistanceJointDef {
                        length: i as f32,
                        ..DistanceJointDef::default()
                    },
                )
                .expect("star joint");
            world
                .set_joint_schedule(
                    j,
                    JointSchedule {
                        priority,
                        ..JointSchedule::default()
                    },
                )
                .expect("crowded band");
        }
    }
    a.step(DT);
    b.step(DT);
    assert!(
        a.solver_schedule_stats()
            .overflow_by_priority
            .iter()
            .sum::<usize>()
            > 0
    );
    assert_ne!(body_bits(&a, &ids), body_bits(&b, &ids));
    a.validate().expect("overflow graph");
    let (_, mut resumed): (u64, World) = restore(&snapshot(&a, 1).expect("snapshot")).expect("restore");
    for _ in 0..30 {
        a.step(DT);
        b.step(DT);
        resumed.step(DT);
        assert_eq!(a.state_hash(), resumed.state_hash());
    }
}

#[test]
#[ignore = "20,000-box and 30-ragdoll color occupancy measurement"]
fn color_band_overflow_measurements() {
    for bands in [false, true] {
        let mut world = World::new(WorldDef {
            enable_sleep: false,
            ..WorldDef::default()
        });
        let floor = ground(&mut world);
        // Match the existing 20,000-body benchmark's 40 x 50 x 10 falling grid.
        let mut previous = vec![floor; 40 * 50];
        for layer in 0..10 {
            for x in 0..40 {
                for z in 0..50 {
                    let body = world
                        .create_body(&BodyDef::new(
                            BodyType::Dynamic,
                            Vec3::new(
                                (x as f32 - 20.0) * 0.6,
                                0.3 + layer as f32 * 0.6,
                                (z as f32 - 25.0) * 0.6,
                            ),
                            ShapeDef::new(Shape::Hull(Hull::make_cube(0.25))),
                        ))
                        .expect("grid box");
                    let slot = x * 50 + z;
                    if bands {
                        world
                            .set_contact_priority(previous[slot], body, (layer % 4) as u8)
                            .expect("band");
                    }
                    previous[slot] = body;
                }
            }
        }
        let mut max_overflow = 0;
        let mut max_constraints = 0;
        for _ in 0..300 {
            world.step(DT);
            let stats = world.solver_schedule_stats();
            max_overflow = max_overflow.max(stats.overflow_by_priority.iter().sum::<usize>());
            max_constraints = max_constraints.max(stats.constraints_by_priority.iter().sum::<usize>());
        }
        world.validate().expect("grid colors");
        println!(
            "20,000 boxes bands={bands}: peak overflow={max_overflow}, peak constraints={max_constraints}, last={:?}",
            world.solver_schedule_stats()
        );

        let mut world = World::new(WorldDef {
            enable_sleep: false,
            substeps: 8,
            ..WorldDef::default()
        });
        ground(&mut world);
        for idx in 0..30 {
            let layer = idx / 6;
            let slot = idx % 6;
            let offset = if layer % 2 == 1 { 0.35 } else { 0.0 };
            let r = RagdollSettings::humanoid(
                Vec3::new(
                    (slot % 3) as f32 * 1.4 + offset,
                    0.5 + layer as f32 * 2.0,
                    (slot / 3) as f32 * 1.4 - offset,
                ),
                RagdollSettings::RAGDOLL_PROFILE,
            )
            .create_ragdoll(&mut world, idx as u32)
            .expect("pile ragdoll");
            if bands {
                for (i, j) in r.joint_ids().iter().enumerate() {
                    if let Some(j) = j {
                        world
                            .set_joint_schedule(
                                *j,
                                JointSchedule {
                                    priority: r.constraint_priorities()[i].min(3) as u8,
                                    ..JointSchedule::default()
                                },
                            )
                            .expect("ragdoll band");
                    }
                }
            }
        }
        let mut max_overflow = 0;
        let mut max_constraints = 0;
        for _ in 0..180 {
            world.step(DT);
            let stats = world.solver_schedule_stats();
            max_overflow = max_overflow.max(stats.overflow_by_priority.iter().sum::<usize>());
            max_constraints = max_constraints.max(stats.constraints_by_priority.iter().sum::<usize>());
        }
        world.validate().expect("pile colors");
        println!(
            "30 ragdolls bands={bands}: peak overflow={max_overflow}, peak constraints={max_constraints}, last={:?}",
            world.solver_schedule_stats()
        );
    }
}

#[test]
fn priority_bands_change_shared_body_solve_order() {
    let (mut a, ids, joints) = chain(SubstepMultiplier::One);
    let (mut b, _, _) = chain(SubstepMultiplier::One);
    for (i, &j) in joints.iter().enumerate() {
        a.set_joint_schedule(
            j,
            JointSchedule {
                priority: (i % 4) as u8,
                ..JointSchedule::default()
            },
        )
        .expect("forward");
        b.set_joint_schedule(
            j,
            JointSchedule {
                priority: (3 - i % 4) as u8,
                ..JointSchedule::default()
            },
        )
        .expect("reverse");
    }
    for _ in 0..30 {
        a.step(DT);
        b.step(DT);
    }
    assert_ne!(
        body_bits(&a, &ids),
        body_bits(&b, &ids),
        "priority must affect coupled constraints"
    );
}

#[test]
fn island_substeps_match_uniform_reference_and_all_overrides_round_trip() {
    let mut mixed = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    let floor = ground(&mut mixed);
    let mut cases = Vec::new();
    for (i, multiplier) in [
        SubstepMultiplier::One,
        SubstepMultiplier::Two,
        SubstepMultiplier::Four,
    ]
    .into_iter()
    .enumerate()
    {
        let x = i as f32 * 5.0;
        let ids = stack(&mut mixed, x, 4);
        mixed
            .set_body_substep_multiplier(ids[0], multiplier)
            .expect("request");
        let mut reference = World::new(WorldDef {
            substeps: 4 * multiplier.factor(),
            enable_sleep: false,
            ..WorldDef::default()
        });
        ground(&mut reference);
        let reference_ids = stack(&mut reference, x, 4);
        cases.push((ids, reference, reference_ids));
    }
    for _ in 0..120 {
        mixed.step(DT);
        for (ids, reference, reference_ids) in &mut cases {
            reference.step(DT);
            assert_eq!(body_bits(&mixed, ids), body_bits(reference, reference_ids));
        }
    }
    mixed
        .set_contact_priority(floor, cases[0].0[0], 3)
        .expect("contact priority");
    let bytes = snapshot(&mixed, 120).expect("all maps saved");
    let (_, mut replay): (u64, World) = restore(&bytes).expect("all maps restored");
    assert_eq!(mixed.state_hash(), replay.state_hash());
    for _ in 0..30 {
        mixed.step(DT);
        replay.step(DT);
        assert_eq!(mixed.state_hash(), replay.state_hash());
    }
}

#[test]
fn scheduling_strict_fast_hash_and_snapshot_continuation() {
    let (mut strict, ids, joints) = chain(SubstepMultiplier::Four);
    let (mut fast, _, _) = chain_with_mode(SubstepMultiplier::Four, Mode::Fast);
    for (i, &joint) in joints.iter().enumerate() {
        let settings = JointSchedule {
            priority: (i % 4) as u8,
            multiplier: SubstepMultiplier::Four,
        };
        strict.set_joint_schedule(joint, settings).expect("strict");
        fast.set_joint_schedule(joint, settings).expect("fast");
    }
    strict
        .set_body_substep_multiplier(ids[1], SubstepMultiplier::Two)
        .expect("body request");
    fast.set_body_substep_multiplier(ids[1], SubstepMultiplier::Two)
        .expect("body request");
    for _ in 0..120 {
        strict.step(DT);
        fast.step(DT);
        assert_eq!(strict.state_hash(), fast.state_hash());
    }
    let (_, mut replay): (u64, World) = restore(&snapshot(&strict, 120).expect("save")).expect("load");
    for _ in 0..30 {
        strict.step(DT);
        fast.step(DT);
        replay.step(DT);
        assert_eq!(strict.state_hash(), fast.state_hash());
        assert_eq!(strict.state_hash(), replay.state_hash());
    }
    println!(
        "PLATFORM LEGS: scheduling_strict_fast_hash_and_snapshot_continuation {:#018x}",
        strict.state_hash()
    );
    // ADR-15064. The previous word `0x2f527d647a86e37c` hashed the schedule first and
    // omitted world-def settings and sorted pair keys. After 150 steps the body
    // positions, linear velocities and rotations are the same (no contacts, no fast
    // bodies); only the snapshot fold moved.
    const GOLDEN: u64 = 0xd2ab_66a4_8d30_7116;
    assert_eq!(strict.state_hash(), GOLDEN, "scheduling golden changed");
}

#[test]
fn scheduling_survives_sleep_wake_and_return_to_one_priority_class() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut ids = Vec::new();
    let mut joints = Vec::new();
    for i in 0..5 {
        let body = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(i as f32, 0.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
            ))
            .expect("body");
        if let Some(&previous) = ids.last() {
            joints.push(
                world
                    .create_distance_joint(
                        previous,
                        body,
                        &DistanceJointDef {
                            length: 1.0,
                            ..DistanceJointDef::default()
                        },
                    )
                    .expect("joint"),
            );
        }
        ids.push(body);
    }
    for (i, &joint) in joints.iter().enumerate() {
        world
            .set_joint_schedule(
                joint,
                JointSchedule {
                    priority: i as u8,
                    multiplier: SubstepMultiplier::Four,
                },
            )
            .expect("schedule");
    }
    for _ in 0..180 {
        world.step(DT);
        world.validate().expect("sleep transition invariants");
    }
    assert!(ids.iter().all(|&id| !world.is_awake(id)));
    let (_, mut resumed): (u64, World) =
        restore(&snapshot(&world, 180).expect("sleep save")).expect("sleep restore");
    for w in [&mut world, &mut resumed] {
        w.set_body_substep_multiplier(ids[0], SubstepMultiplier::Two)
            .expect("wake");
        assert!(ids.iter().all(|&id| w.is_awake(id)));
        for &joint in &joints {
            w.set_joint_schedule(joint, JointSchedule::default())
                .expect("clear bands");
        }
        w.step(DT);
        w.validate().expect("restored full color range");
        assert_eq!(w.solver_schedule_stats().priority_classes, 1);
        assert!(
            ids.iter()
                .all(|&id| w.island_substep_multiplier(id).expect("island") == SubstepMultiplier::Two)
        );
    }
    assert_eq!(world.state_hash(), resumed.state_hash());
}

#[test]
fn island_isolation_survives_foreign_contact_removal_in_overflow() {
    for force_overflow in [false, true] {
        let build = |multiplier| {
            let mut world = World::new(WorldDef {
                force_overflow,
                enable_sleep: false,
                ..WorldDef::default()
            });
            ground(&mut world);
            // The moving rig is created first so its contact removals can move later records.
            let ragdoll =
                RagdollSettings::humanoid(Vec3::new(5.0, 0.0, 0.0), RagdollSettings::RAGDOLL_PROFILE)
                    .create_ragdoll(&mut world, 0)
                    .expect("moving rig");
            let boxes = stack(&mut world, 0.0, 4);
            world
                .set_body_substep_multiplier(ragdoll.body_id(0), multiplier)
                .expect("request");
            world.set_linear_velocity(ragdoll.body_id(3), Vec3::new(0.0, 0.0, 20.0));
            (world, boxes)
        };
        let (mut normal, normal_boxes) = build(SubstepMultiplier::One);
        let (mut extra, extra_boxes) = build(SubstepMultiplier::Four);
        for tick in 0..180 {
            normal.step(DT);
            extra.step(DT);
            assert_eq!(
                extra
                    .island_substep_multiplier(extra_boxes[0])
                    .expect("independent island"),
                SubstepMultiplier::One
            );
            assert_eq!(
                body_bits(&normal, &normal_boxes),
                body_bits(&extra, &extra_boxes),
                "unrelated island changed at tick {tick}, force_overflow={force_overflow}"
            );
        }
    }
}

#[test]
fn distant_substeps_preserve_busy_island_when_priority_island_sleeps() {
    let build = |multiplier| {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            ..WorldDef::default()
        });
        let floor = ground(&mut world);
        let mut busy_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.49, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        busy_def.enable_sleep = false;
        let busy = world.create_body(&busy_def).expect("busy body");
        for i in 0..24 {
            world
                .create_distance_joint(
                    floor,
                    busy,
                    &DistanceJointDef {
                        base: JointDef {
                            local_frame_a: regia_phys_core::linalg::Transform::new(
                                Vec3::new((i as f32 - 12.0) * 0.03, 1.5, 0.0),
                                regia_phys_core::Quaternion::IDENTITY,
                            ),
                            collide_connected: true,
                            ..JointDef::default()
                        },
                        length: 1.0,
                        ..DistanceJointDef::default()
                    },
                )
                .expect("busy constraint");
        }
        let anchor_def = BodyDef::new(
            BodyType::Static,
            Vec3::new(100.0, 10.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
        );
        let anchor = world.create_body(&anchor_def).expect("distant anchor");
        let mut rotor_def = anchor_def;
        rotor_def.body_type = BodyType::Dynamic;
        rotor_def.angular_damping = 60.0;
        rotor_def.sleep_threshold = 0.0085;
        let rotor = world.create_body(&rotor_def).expect("distant rotor");
        for priority in 1..=3 {
            let joint = world
                .create_revolute_joint(
                    anchor,
                    rotor,
                    &regia_phys_core::joint::RevoluteJointDef::default(),
                )
                .expect("free hinge");
            world
                .set_joint_schedule(
                    joint,
                    JointSchedule {
                        priority,
                        ..JointSchedule::default()
                    },
                )
                .expect("fixed priority");
        }
        world.set_angular_velocity(rotor, Vec3::Z);
        world
            .set_body_substep_multiplier(rotor, multiplier)
            .expect("rotor request");
        (world, busy, rotor)
    };
    let (mut normal, busy, rotor) = build(SubstepMultiplier::One);
    let (mut extra, extra_busy, extra_rotor) = build(SubstepMultiplier::Four);
    let mut different_sleep_tick = false;
    for tick in 0..90 {
        normal.step(DT);
        extra.step(DT);
        different_sleep_tick |= normal.is_awake(rotor) != extra.is_awake(extra_rotor);
        assert_eq!(
            extra
                .island_substep_multiplier(extra_busy)
                .expect("unrequested island"),
            SubstepMultiplier::One
        );
        assert_eq!(
            body_bits(&normal, &[busy]),
            body_bits(&extra, &[extra_busy]),
            "distant priority-island sleep changed unrequested body at tick {tick}; awake={:?}, classes={:?}",
            (normal.is_awake(rotor), extra.is_awake(extra_rotor)),
            (
                normal.solver_schedule_stats().priority_classes,
                extra.solver_schedule_stats().priority_classes
            )
        );
        normal.validate().expect("normal graph");
        extra.validate().expect("extra graph");
    }
    assert!(
        different_sleep_tick,
        "fixture must cross the active-class transition"
    );
}

#[test]
fn a_single_class_island_recovers_the_full_palette_while_other_classes_remain() {
    collapse_chain_to_one_class(false);
}

#[test]
fn a_world_anchored_joint_edit_that_collapses_its_island_recovers_the_full_palette() {
    // The last edit lands on the joint whose first body is the static anchor, so the collapsed
    // island has to be found through the joint rather than through that body.
    collapse_chain_to_one_class(true);
}

fn collapse_chain_to_one_class(anchor_edit_last: bool) {
    let build = |mixed| {
        let (mut world, _, joints) = chain(SubstepMultiplier::One);
        for (i, &joint) in joints.iter().enumerate() {
            world
                .set_joint_schedule(
                    joint,
                    JointSchedule {
                        priority: if mixed { (i % 4) as u8 } else { 3 },
                        ..JointSchedule::default()
                    },
                )
                .expect("chain priority");
        }
        let anchor = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(100.0, 45.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
            ))
            .expect("far anchor");
        let body = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(100.0, 44.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1)),
            ))
            .expect("far body");
        let far_joint = world
            .create_distance_joint(anchor, body, &DistanceJointDef::default())
            .expect("far joint");
        world
            .set_joint_schedule(
                far_joint,
                JointSchedule {
                    priority: if mixed { 0 } else { 3 },
                    ..JointSchedule::default()
                },
            )
            .expect("far priority");
        world.step(0.0);
        (world, joints)
    };
    let (mut world, joints) = build(true);
    let (reference, _) = build(false);
    assert_eq!(reference.solver_schedule_stats().priority_classes, 1);
    let order: Vec<_> = if anchor_edit_last {
        joints.iter().rev().copied().collect()
    } else {
        joints.clone()
    };
    for joint in order {
        world
            .set_joint_schedule(
                joint,
                JointSchedule {
                    priority: 3,
                    ..JointSchedule::default()
                },
            )
            .expect("collapse one island");
    }
    let (_, mut edited_replay): (u64, World) =
        restore(&snapshot(&world, 1).expect("save edits")).expect("restore edits");
    world.step(0.0);
    edited_replay.step(0.0);
    assert_eq!(world.state_hash(), edited_replay.state_hash());
    assert_eq!(world.solver_schedule_stats().priority_classes, 2);
    for &joint in &joints {
        assert_eq!(
            world.joint_color(joint),
            reference.joint_color(joint),
            "singleton island must recover the original full-palette layout"
        );
    }
    world.validate().expect("full-palette graph");
    let (_, mut replay): (u64, World) = restore(&snapshot(&world, 2).expect("save")).expect("restore");
    for _ in 0..10 {
        world.step(DT);
        replay.step(DT);
        assert_eq!(world.state_hash(), replay.state_hash());
    }
}
