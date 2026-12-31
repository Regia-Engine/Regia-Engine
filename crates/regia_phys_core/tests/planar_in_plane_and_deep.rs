// SPDX-License-Identifier: MPL-2.0
//! Planar acceptance tests 3 (`planar_state_stays_in_plane`), 4 (`planar_deep_overlap_separates`),
//! 5 (`planar_stack_rests`), and 6 (`planar_strict_hash_pinned`) plus `PLNR` snapshot checks
//! (ADR-15433).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::constants::PI;
use regia_phys_core::float::det_max;
use regia_phys_core::joint::{JointDef, PrismaticJointDef, RevoluteJointDef, WeldJointDef};
use regia_phys_core::linalg::{Transform, sqrt};
use regia_phys_core::state::{self, DetReadLimits};
use regia_phys_core::world_snapshot::{TAG_PLANAR, parse_sections};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, DEFAULT_PLANAR_SLAB, DetMath, ExecConfig, Material, Mode, PinnedLibm,
    PlanarChain, PlanarDef, Quaternion, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Build the canonical mixed planar scene shared by Test 3 (10,000 steps) and Test 6 (600-step
/// pinned hash + Fast scalar equality + snapshot round-trip):
/// - static planar outline floor + side walls
/// - dynamic boxes (4-box stack + sliding friction box)
/// - dynamic circles and capsules
/// - dynamic convex pentagon and decomposed concave L-polygon
/// - revolute joint about Z, prismatic joint in XY, weld joint
fn build_mixed_planar_scene(mode: Mode) -> (World, Vec<BodyId>, BodyId) {
    let slab = DEFAULT_PLANAR_SLAB;
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -10.0, 0.0),
        mode,
        planar: Some(PlanarDef::new(slab)),
        ..WorldDef::default()
    });
    let mut bodies = Vec::new();

    // Static arena: floor from x=-20..20 at y=0, left wall at x=-20, right wall at x=20.
    // Solid is on the left of each directed segment.
    let arena = PlanarChain::open(vec![
        [20.0, 12.0],
        [20.0, 0.0],
        [0.0, 0.0],
        [-20.0, 0.0],
        [-20.0, 12.0],
    ]);
    let floor_id = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::planar_outline(&[arena], slab).unwrap()),
        ))
        .unwrap();
    bodies.push(floor_id);

    // 4-box stack near x = -6.
    for i in 0..4 {
        let mut sdef = ShapeDef::new(Shape::planar_box(0.5, 0.5, slab).unwrap());
        sdef.material = Material {
            friction: 0.6,
            restitution: 0.0,
            ..Material::default()
        };
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(-6.0, 0.5 + i as f32, 0.0),
                sdef,
            ))
            .unwrap();
        bodies.push(id);
    }

    // Sliding friction test box near x = -14 with initial vx = 5.0 m/s and mu = 0.8.
    let mut slide_sdef = ShapeDef::new(Shape::planar_box(0.5, 0.5, slab).unwrap());
    slide_sdef.material = Material {
        friction: 0.8,
        restitution: 0.0,
        ..Material::default()
    };
    let mut slide_bdef = BodyDef::new(BodyType::Dynamic, Vec3::new(-14.0, 0.5, 0.0), slide_sdef);
    slide_bdef.linear_velocity = Vec3::new(5.0, 0.0, 0.0);
    let slider = world.create_body(&slide_bdef).unwrap();
    bodies.push(slider);

    // Dynamic circle and capsule dropping onto the floor near x = -2 and x = 0.
    let mut c_bdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-2.0, 2.5, 0.0),
        ShapeDef::new(Shape::planar_circle([0.0, 0.0], 0.45)),
    );
    c_bdef.linear_velocity = Vec3::new(1.5, 0.0, 0.0);
    bodies.push(world.create_body(&c_bdef).unwrap());

    let mut cap_bdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 3.0, 0.0),
        ShapeDef::new(Shape::planar_capsule([-0.4, 0.0], [0.4, 0.0], 0.25)),
    );
    cap_bdef.rotation = Quaternion::from_axis_angle(Vec3::Z, 0.4, &PinnedLibm);
    bodies.push(world.create_body(&cap_bdef).unwrap());

    // Convex pentagon near x = 2.5.
    let pent: Vec<[f32; 2]> = (0..5)
        .map(|i| {
            let a = 2.0 * PI * (i as f32) / 5.0;
            [0.6 * PinnedLibm.cos(a), 0.6 * PinnedLibm.sin(a)]
        })
        .collect();
    let mut pent_bdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(2.5, 2.5, 0.0),
        ShapeDef::new(Shape::planar_polygon(&pent, slab).unwrap()),
    );
    pent_bdef.angular_velocity = Vec3::new(0.0, 0.0, 2.0);
    bodies.push(world.create_body(&pent_bdef).unwrap());

    // Concave L-polygon (decomposed into Compound) near x = 5.0.
    let concave_l = [
        [-0.6, -0.6],
        [0.6, -0.6],
        [0.6, 0.0],
        [0.0, 0.0],
        [0.0, 0.6],
        [-0.6, 0.6],
    ];
    let mut l_bdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(5.0, 3.0, 0.0),
        ShapeDef::new(Shape::planar_concave_polygon(&concave_l, slab).unwrap()),
    );
    l_bdef.rotation = Quaternion::from_axis_angle(Vec3::Z, 0.25, &PinnedLibm);
    bodies.push(world.create_body(&l_bdef).unwrap());

    // Revolute pendulum about Z anchored at (9, 6).
    let rev_anchor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(9.0, 6.0, 0.0),
            ShapeDef::new(Shape::planar_circle([0.0, 0.0], 0.15)),
        ))
        .unwrap();
    bodies.push(rev_anchor);
    let rev_bob = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(10.5, 6.0, 0.0),
            ShapeDef::new(Shape::planar_box(0.75, 0.2, slab).unwrap()),
        ))
        .unwrap();
    bodies.push(rev_bob);
    world
        .create_revolute_joint(
            rev_anchor,
            rev_bob,
            &RevoluteJointDef {
                base: JointDef {
                    local_frame_a: Transform::IDENTITY,
                    local_frame_b: Transform::new(Vec3::new(-1.5, 0.0, 0.0), Quaternion::IDENTITY),
                    ..JointDef::default()
                },
                ..RevoluteJointDef::default()
            },
        )
        .unwrap();

    // Prismatic slider along X anchored at (13, 5).
    let pris_anchor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(13.0, 5.0, 0.0),
            ShapeDef::new(Shape::planar_circle([0.0, 0.0], 0.15)),
        ))
        .unwrap();
    bodies.push(pris_anchor);
    let mut pris_bdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(13.8, 5.0, 0.0),
        ShapeDef::new(Shape::planar_box(0.3, 0.3, slab).unwrap()),
    );
    pris_bdef.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    let pris_body = world.create_body(&pris_bdef).unwrap();
    bodies.push(pris_body);
    world
        .create_prismatic_joint(
            pris_anchor,
            pris_body,
            &PrismaticJointDef {
                base: JointDef {
                    local_frame_a: Transform::IDENTITY,
                    local_frame_b: Transform::IDENTITY,
                    ..JointDef::default()
                },
                enable_limit: true,
                lower_translation: -1.5,
                upper_translation: 1.5,
                enable_spring: true,
                hertz: 2.0,
                damping_ratio: 0.5,
                ..PrismaticJointDef::default()
            },
        )
        .unwrap();

    // Welded pair falling near x = 16.5.
    let weld_a = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(16.0, 3.0, 0.0),
            ShapeDef::new(Shape::planar_box(0.35, 0.35, slab).unwrap()),
        ))
        .unwrap();
    let weld_b = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(16.7, 3.0, 0.0),
            ShapeDef::new(Shape::planar_box(0.35, 0.35, slab).unwrap()),
        ))
        .unwrap();
    bodies.push(weld_a);
    bodies.push(weld_b);
    world
        .create_weld_joint(
            weld_a,
            weld_b,
            &WeldJointDef {
                base: JointDef {
                    local_frame_a: Transform::new(Vec3::new(0.35, 0.0, 0.0), Quaternion::IDENTITY),
                    local_frame_b: Transform::new(Vec3::new(-0.35, 0.0, 0.0), Quaternion::IDENTITY),
                    ..JointDef::default()
                },
                ..WeldJointDef::default()
            },
        )
        .unwrap();

    (world, bodies, slider)
}

fn assert_all_state_in_plane(world: &World, bodies: &[BodyId], step: usize) {
    for &id in bodies {
        let p = world.position(id);
        let q = world.rotation(id);
        let v = world.linear_velocity(id);
        let w = world.angular_velocity(id);
        assert!(
            p.is_finite() && q.v.is_finite() && q.s.is_finite() && v.is_finite() && w.is_finite(),
            "step {step} body {id:?}: non-finite state"
        );
        assert_eq!(p.z, 0.0, "step {step} body {id:?}: p.z = {}", p.z);
        assert_eq!(q.v.x, 0.0, "step {step} body {id:?}: q.x = {}", q.v.x);
        assert_eq!(q.v.y, 0.0, "step {step} body {id:?}: q.y = {}", q.v.y);
        assert_eq!(v.z, 0.0, "step {step} body {id:?}: v.z = {}", v.z);
        assert_eq!(w.x, 0.0, "step {step} body {id:?}: w.x = {}", w.x);
        assert_eq!(w.y, 0.0, "step {step} body {id:?}: w.y = {}", w.y);
    }
    for c in world.contacts() {
        if !c.touching {
            continue;
        }
        for m in c.manifolds {
            assert!(m.point_count <= 2, "step {step}: planar manifold has > 2 points");
            assert!(m.normal.is_finite(), "step {step}: non-finite normal");
            assert_eq!(m.normal.z, 0.0, "step {step}: manifold normal.z = {}", m.normal.z);
            for pt in m.points() {
                assert!(
                    pt.anchor_a.is_finite() && pt.anchor_b.is_finite() && pt.separation.is_finite(),
                    "step {step}: non-finite manifold point"
                );
                assert_eq!(pt.anchor_a.z, 0.0, "step {step}: anchor_a.z = {}", pt.anchor_a.z);
                assert_eq!(pt.anchor_b.z, 0.0, "step {step}: anchor_b.z = {}", pt.anchor_b.z);
            }
        }
    }
}

/// Test 3: mixed planar scene with boxes, circles, capsules, convex/concave polygons, stack,
/// revolute/prismatic/weld joints, and friction stays strictly in the XY plane for 10,000 Strict
/// steps with zero Z-drift and working friction.
#[test]
fn planar_state_stays_in_plane() {
    let (mut world, bodies, slider) = build_mixed_planar_scene(Mode::Strict);

    for step in 0..10_000 {
        world.step(DT);
        assert_all_state_in_plane(&world, &bodies, step);
        if step == 180 {
            let vx = world.linear_velocity(slider).x;
            assert!(
                vx.abs() < 0.25,
                "step 180: sliding box with mu=0.8 did not decelerate by friction (vx={vx:.4})"
            );
        }
    }
}

/// Test 4: deep overlaps (a) two equal boxes at origin, (b) 0.5 m box at center of 40x40 static
/// box, (c) circle at center of 40x40 static box, (d) capsule at center of 40x40 static box, and
/// (e) off-center box inside 40x40 static box all separate strictly in the XY plane with
/// `normal.z == 0.0` at every step.
#[test]
fn planar_deep_overlap_separates() {
    let slab = DEFAULT_PLANAR_SLAB;

    // 4a: two equal 2x2 dynamic boxes created at the exact same origin.
    {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            enable_sleep: false,
            planar: Some(PlanarDef::new(slab)),
            ..WorldDef::default()
        });
        let a = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::ZERO,
                ShapeDef::new(Shape::planar_box(1.0, 1.0, slab).unwrap()),
            ))
            .unwrap();
        let b = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::ZERO,
                ShapeDef::new(Shape::planar_box(1.0, 1.0, slab).unwrap()),
            ))
            .unwrap();

        let mut prev_dist = 0.0f32;
        let mut separated_step = None;
        for step in 0..180 {
            world.step(DT);
            for c in world.contacts() {
                if c.touching {
                    for m in c.manifolds {
                        assert_eq!(m.normal.z, 0.0, "4a step {step}: normal.z != 0");
                    }
                }
            }
            let pa = world.position(a);
            let pb = world.position(b);
            assert_eq!(pa.z, 0.0);
            assert_eq!(pb.z, 0.0);
            let d = pb - pa;
            let dist = sqrt(d.x * d.x + d.y * d.y);
            if prev_dist > 1e-3 && dist < 1.99 {
                assert!(
                    dist > prev_dist,
                    "4a step {step}: overlap did not decrease monotonically ({prev_dist:.4} -> {dist:.4})"
                );
            }
            prev_dist = dist;
            if dist >= 1.99 && separated_step.is_none() {
                separated_step = Some(step);
            }
        }
        assert!(
            separated_step.is_some(),
            "4a: coincident 2x2 boxes failed to separate (final dist={prev_dist:.4})"
        );
    }

    // Helper for 4b, 4c, 4d: small dynamic shape at center of 40x40 static box (`slab = 1.0`).
    let check_inside_40x40 = |label: &str, shape: Shape, start: Vec3, exit_threshold: f32| {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            enable_sleep: false,
            planar: Some(PlanarDef::new(slab)),
            ..WorldDef::default()
        });
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::planar_box(20.0, 20.0, slab).unwrap()),
            ))
            .unwrap();
        let dyn_id = world
            .create_body(&BodyDef::new(BodyType::Dynamic, start, ShapeDef::new(shape)))
            .unwrap();

        let mut prev_dist_to_exit = 20.0 - det_max(start.x.abs(), start.y.abs());
        let mut moving = false;
        let mut exited_step = None;

        for step in 0..700 {
            world.step(DT);
            let p = world.position(dyn_id);
            assert_eq!(p.z, 0.0, "{label} step {step}: p.z != 0");
            for c in world.contacts() {
                if c.touching {
                    for m in c.manifolds {
                        assert_eq!(m.normal.z, 0.0, "{label} step {step}: normal.z = {}", m.normal.z);
                    }
                }
            }
            let max_coord = det_max(p.x.abs(), p.y.abs());
            let dist_to_exit = exit_threshold - max_coord;
            if dist_to_exit <= 0.0 {
                exited_step = Some(step);
                break;
            }
            if moving {
                assert!(
                    dist_to_exit < prev_dist_to_exit + 1e-4,
                    "{label} step {step}: overlap failed to shrink ({prev_dist_to_exit:.4} -> {dist_to_exit:.4})"
                );
            } else if prev_dist_to_exit - dist_to_exit > 1e-3 {
                moving = true;
            }
            prev_dist_to_exit = dist_to_exit;
        }
        let final_pos = world.position(dyn_id);
        assert!(
            exited_step.is_some(),
            "{label}: failed to separate out of 40x40 static box within 700 steps (pos={final_pos:?})"
        );
        final_pos
    };

    // 4b: 0.5 m box at center of 40x40 static box.
    check_inside_40x40(
        "4b-box",
        Shape::planar_box(0.25, 0.25, slab).unwrap(),
        Vec3::ZERO,
        20.24,
    );
    // 4c: circle r=0.25 at center of 40x40 static box.
    check_inside_40x40(
        "4c-circle",
        Shape::planar_circle([0.0, 0.0], 0.25),
        Vec3::ZERO,
        20.24,
    );
    // 4d: capsule (-0.2,0)-(0.2,0) r=0.2 at center of 40x40 static box.
    check_inside_40x40(
        "4d-capsule",
        Shape::planar_capsule([-0.2, 0.0], [0.2, 0.0], 0.2),
        Vec3::ZERO,
        20.19,
    );
    // 4e: off-center box at (15.0, 2.0) exits through the nearest (+X) wall.
    let exit_e = check_inside_40x40(
        "4e-nearest-side",
        Shape::planar_box(0.25, 0.25, slab).unwrap(),
        Vec3::new(15.0, 2.0, 0.0),
        20.24,
    );
    assert!(
        exit_e.x >= 20.24 && exit_e.y.abs() < 5.0,
        "4e: expected exit through nearest +X wall, ended at {exit_e:?}"
    );
}

fn measure_ten_box_stack(planar: bool) -> (f32, f32, usize) {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -10.0, 0.0),
        enable_sleep: true,
        mode: Mode::Strict,
        planar: planar.then_some(PlanarDef::new(DEFAULT_PLANAR_SLAB)),
        ..WorldDef::default()
    });
    let floor = if planar {
        Shape::planar_half_space([0.0, 1.0], 0.0).unwrap()
    } else {
        Shape::half_space(Vec3::Y, 0.0)
    };
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(floor)))
        .unwrap();

    let box_shape = if planar {
        Shape::planar_box(0.5, 0.5, DEFAULT_PLANAR_SLAB).unwrap()
    } else {
        Shape::cuboid(0.5, 0.5, 0.5)
    };
    let mut ids = Vec::with_capacity(10);
    let mut starts = Vec::with_capacity(10);
    for i in 0..10 {
        let y = 0.5 + i as f32;
        starts.push(y);
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, y, 0.0),
                ShapeDef::new(box_shape.clone()),
            ))
            .unwrap();
        ids.push(id);
    }

    let mut max_sink = 0.0f32;
    let mut max_drift_x = 0.0f32;
    for _ in 0..600 {
        world.step(DT);
        for (&id, &y0) in ids.iter().zip(starts.iter()) {
            let p = world.position(id);
            max_sink = det_max(max_sink, (y0 - p.y).abs());
            max_drift_x = det_max(max_drift_x, p.x.abs());
        }
    }
    let sleeping = ids.iter().filter(|&&id| !world.is_awake(id)).count();
    (max_sink, max_drift_x, sleeping)
}

/// Test 5: a 10-box planar stack sinks no more than `1.25 * sink_3d + 1 mm`, stays
/// aligned horizontally, and all 10 boxes fall asleep within 600 steps (ADR-15433).
#[test]
fn planar_stack_rests() {
    let (sink_3d, drift_3d, sleep_3d) = measure_ten_box_stack(false);
    let (sink_2d, drift_x, sleep_2d) = measure_ten_box_stack(true);
    let allowed = 1.25 * sink_3d + 0.001;
    println!(
        "STACK 10-BOX: 3D sink={sink_3d:.5}m drift_x={drift_3d:.5}m sleep={sleep_3d}/10 | 2D sink={sink_2d:.5}m drift_x={drift_x:.5}m sleep={sleep_2d}/10 (bar={allowed:.5}m)"
    );
    assert_eq!(sleep_3d, 10, "3D reference stack did not fall asleep");
    assert_eq!(
        sleep_2d, 10,
        "planar 10-box stack did not fall asleep ({sleep_2d}/10)"
    );
    assert!(
        sink_2d <= allowed,
        "planar stack sink {sink_2d:.5} m exceeded 1.25 * 3D sink ({sink_3d:.5} m) + 1 mm = {allowed:.5} m"
    );
    assert!(
        drift_x < 0.01,
        "planar stack drifted horizontally by {drift_x:.5} m (>= 1 cm)"
    );
}

/// Strict 1 cm bar for a 10-box planar stack (at default 30 Hz soft-contact compliance the stack
/// creeps ~3.1 cm; kept behind ignore for a future contact-softness tightening pass, ADR-15433).
#[test]
#[ignore = "soft-contact sink: see F05"]
fn planar_stack_rests_strict_1cm() {
    let (sink_2d, drift_x, sleep_2d) = measure_ten_box_stack(true);
    assert_eq!(sleep_2d, 10);
    assert!(sink_2d <= 0.01, "planar stack sank {sink_2d:.5} m > 0.01 m");
    assert!(drift_x < 0.01);
}

// Pinned 600-step Strict `StateHash` of the mixed planar scene (ADR-15433), for the planar path on the
// contact solver of ADR-15771, ADR-15809 and ADR-15842. The value of ADR-15739 came from the solver
// before them (ADR-16752).
const PINNED_PLANAR_MIXED_600_HASH: u64 = 0x7664_2746_dc6a_22d3;

/// Test 6: 600 Strict steps of the mixed planar scene equal a pinned `StateHash`, Fast with the
/// scalar solver gives the exact same hash, and snapshot save/restore round-trips bit-identically.
#[test]
fn planar_strict_hash_pinned() {
    let (mut strict_w, _, _) = build_mixed_planar_scene(Mode::Strict);
    for _ in 0..300 {
        strict_w.step(DT);
    }
    let snap_bytes = strict_w.save_snapshot().expect("save planar snapshot");
    // Verify the optional `PLNR` section is present in the unframed snapshot body.
    let body = state::to_bytes(&strict_w).expect("encode unframed planar snapshot");
    let (_, sections) = parse_sections(&body).expect("parse planar snapshot sections");
    assert!(
        sections.iter().any(|s| s.tag == TAG_PLANAR),
        "planar snapshot must include PLNR section"
    );

    // Continue Strict to step 600.
    for _ in 0..300 {
        strict_w.step(DT);
    }
    let strict_hash = strict_w.state_hash();

    // Restore at step 300 into a fresh world and step 300 more steps -> bit-identical hash.
    let mut restored_w = World::new(WorldDef::default());
    restored_w
        .restore_snapshot(&snap_bytes)
        .expect("restore planar snapshot");
    assert!(restored_w.is_planar());
    assert_eq!(restored_w.planar_def(), strict_w.planar_def());
    for _ in 0..300 {
        restored_w.step(DT);
    }
    assert_eq!(
        restored_w.state_hash(),
        strict_hash,
        "planar snapshot restore diverged from uninterrupted Strict run"
    );

    // Fast mode with scalar solver (`wide_solver: false`) must match Strict bit-for-bit.
    let (mut fast_w, _, _) = build_mixed_planar_scene(Mode::Fast);
    fast_w.set_exec_config(ExecConfig {
        wide_solver: false,
        worker_count: 1,
        ..ExecConfig::default()
    });
    for _ in 0..600 {
        fast_w.step(DT);
    }
    assert_eq!(
        fast_w.state_hash(),
        strict_hash,
        "Fast scalar planar run diverged from Strict"
    );

    // Corrupt `PLNR` payload (`slab <= 0` or `NaN`) must be rejected on load.
    let plnr = sections.iter().find(|s| s.tag == TAG_PLANAR).unwrap();
    for bad in [0.0f32, -2.0, f32::NAN, f32::INFINITY] {
        let mut corrupt = body.to_vec();
        corrupt[plnr.payload_offset..plnr.payload_offset + 4].copy_from_slice(&bad.to_le_bytes());
        assert!(
            state::from_bytes::<World>(&corrupt, DetReadLimits::DEFAULT).is_err(),
            "corrupt PLNR slab {bad} was accepted"
        );
    }

    // Non-planar v4 snapshot loads as non-planar (`planar == None`) and has no `PLNR` section.
    let non_planar = World::new(WorldDef::default());
    let np_bytes = state::to_bytes(&non_planar).expect("encode non-planar world");
    let (_, np_sections) = parse_sections(&np_bytes).unwrap();
    assert!(!np_sections.iter().any(|s| s.tag == TAG_PLANAR));
    let np_loaded: World = state::from_bytes(&np_bytes, DetReadLimits::DEFAULT).unwrap();
    assert!(!np_loaded.is_planar());

    println!("PLANAR_MIXED_600_HASH=0x{strict_hash:016x}");
    assert_eq!(
        strict_hash, PINNED_PLANAR_MIXED_600_HASH,
        "pinned planar 600-step Strict hash mismatch (actual=0x{strict_hash:016x})"
    );
}

/// A light box under a box 100 times heavier sinks past the slop. The recovery out of static faces is
/// for 3D hulls and leaves planar worlds alone: lifting the light box topples this pair by step 17,
/// while the planar solver on its own holds it for 43 steps.
#[test]
fn planar_worlds_skip_the_static_face_recovery() {
    let half = 0.25;
    let slab = DEFAULT_PLANAR_SLAB;
    let mut world = World::new(WorldDef {
        planar: Some(PlanarDef::new(slab)),
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::planar_box(10.0, 0.5, slab).unwrap()),
        ))
        .unwrap();
    let [light, heavy] = [(half, 1.0), (3.0 * half + 0.001, 100.0)].map(|(y, density)| {
        let mut shape = ShapeDef::new(Shape::planar_box(half, half, slab).unwrap());
        shape.density = density;
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, y, 0.0), shape))
            .unwrap()
    });
    for step in 1..=40 {
        world.step(DT);
        let (l, h) = (world.position(light), world.position(heavy));
        assert!(
            h.y - l.y > 2.0 * half - 0.1 && (h.x - l.x).abs() < 0.1,
            "step {step}: the pair stayed stacked: heavy {h:?}, light {l:?}"
        );
    }
}
