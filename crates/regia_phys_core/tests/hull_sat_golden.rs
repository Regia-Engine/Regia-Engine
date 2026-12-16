// SPDX-License-Identifier: MPL-2.0
//! Strict/Fast cross-arch goldens, rollback snapshot equivalence, and contract tests for
//! `regia_phys_core::collide::HullSatSolver`, `ImpactDamageParams`, and per-part hull import
//! (ADR-15577).
//!
//! Each golden runs identical seeded inputs in both [`Mode::Strict`] and [`Mode::Fast`], asserts
//! both modes produce the exact same hash, prints one `PLATFORM LEGS:` line for x86-64 / aarch64
//! comparison, and checks the hash against a locked constant.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::{
    ColliderShape, ContactSolver, ContactStatics, GroundImpactKind, HullRegistry, HullSatBody, HullSatMeta,
    HullSatParams, HullSatSolver, HullSatWorld, ImpactDamageCurve, ImpactDamageKind, ImpactDamageParams,
    ResponseRule,
};
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::{CollisionModel, DecodeError, HullParams, MAGIC};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::sweep::{SweepParams, Swept, swept_contact, swept_contact_with_face_slack};
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::state;
use regia_phys_core::types::Basis3;
use rng::Rng;

const TAG: u64 = u64::from_le_bytes(*b"RGHSTGLD");

// Locked hashes verified identically across x86-64 and aarch64 in both Mode::Strict and Mode::Fast.
const LOCKED_HOVER_LEGACY_CROWD: u64 = 0x7e7d_582d_70e2_696b;
const LOCKED_SWEPT_AND_LANDING: u64 = 0x6e58_2650_20e0_55b8;
const LOCKED_OBSERVED_RELIEF: u64 = 0x6098_1948_ab32_b1ab;

fn id(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

fn box_corners(lo: [f32; 3], hi: [f32; 3]) -> Vec<[f32; 3]> {
    let mut pts = Vec::with_capacity(8);
    for x in [lo[0], hi[0]] {
        for y in [lo[1], hi[1]] {
            for z in [lo[2], hi[2]] {
                pts.push([x, y, z]);
            }
        }
    }
    pts
}

fn rand_basis(rng: &mut Rng) -> Basis3 {
    let (sy, cy) = sin_cos_small((rng.f32() * 2.0 - 1.0) * 0.7);
    let (sp, cp) = sin_cos_small((rng.f32() * 2.0 - 1.0) * 0.35);
    Basis3 {
        right: Vec3::new(cy, 0.0, -sy),
        up: Vec3::new(-sy * sp, cp, -cy * sp),
        front: Vec3::new(sy * cp, sp, cy * cp),
    }
}

fn rand_vec(rng: &mut Rng, span: f32) -> Vec3 {
    Vec3::new(
        (rng.f32() * 2.0 - 1.0) * span,
        (rng.f32() * 2.0 - 1.0) * span,
        (rng.f32() * 2.0 - 1.0) * span,
    )
}

fn build_test_registry() -> HullRegistry {
    let mut reg = HullRegistry::new();
    let hp = HullParams {
        max_vertices: 32,
        tolerance: 0.02,
        flat_thickness: 0.1,
    };
    let hull_pts = box_corners([-1.5, -1.0, -3.0], [1.5, 2.0, 3.0]);
    let wing_pts = box_corners([3.5, 1.0, -1.0], [5.5, 1.3, 1.0]);
    let wall_pts = box_corners([-12.0, 0.0, -0.15], [12.0, 6.0, 0.15]);

    // Exercise import_with_magic using a non-canonical 8-byte header.
    let tank = CollisionModel::from_part_points(&[("hull", &hull_pts), ("wing", &wing_pts)], &hp)
        .expect("tank model");
    let custom_magic = *b"EXTHUL01";
    let custom_bytes = tank.encode_with_magic(&custom_magic).expect("encode custom");
    reg.import_with_magic("tank", &custom_bytes, &custom_magic)
        .expect("import custom");

    let wall = CollisionModel::from_part_points(&[("slab", &wall_pts)], &hp).expect("wall model");
    let canonical = wall.encode().expect("encode canonical");
    reg.import_canonical("thin_wall", &canonical)
        .expect("import canonical");
    reg
}

struct ArenaStatics {
    bounds: [f32; 4],
    floor: f32,
}

impl ContactStatics for ArenaStatics {
    fn bounds(&self) -> Option<[f32; 4]> {
        Some(self.bounds)
    }

    fn floor_after_motion(&self, _from: Vec3, to: Vec3) -> f32 {
        self.floor + to.x * 0.01
    }
}

fn mix_step(
    mix: &mut Mix,
    stats: &regia_phys_core::collide::HullSatStats,
    solver: &HullSatSolver,
    bodies: &[HullSatBody],
) {
    mix.u64(stats.collision.pairs as u64);
    mix.u64(stats.collision.contacts as u64);
    mix.f32(stats.collision.max_depth);
    mix.u64(stats.impacts.rams as u64);
    mix.u64(stats.impacts.landings as u64);
    mix.u64(stats.impacts.terrain_hits as u64);
    mix.f32(stats.impacts.max_ram_speed);
    mix.f32(stats.impacts.max_landing_speed);
    mix.f32(stats.impacts.damage);
    for r in solver.records() {
        mix.u64((u64::from(r.a.index) << 32) | u64::from(r.b.index));
        for v in [
            r.normal.x,
            r.normal.y,
            r.normal.z,
            r.point.x,
            r.point.y,
            r.point.z,
            r.penetration,
            r.closing_speed,
            r.normal_impulse,
        ] {
            mix.f32(v);
        }
    }
    for d in solver.damages() {
        mix.u64(u64::from(d.body.index));
        mix.f32(d.damage);
        mix.f32(d.max_speed);
    }
    for i in solver.impacts() {
        mix.u64((u64::from(i.a.index) << 32) | u64::from(i.b.index));
        mix.f32(i.speed2);
    }
    for b in bodies {
        b.hash_into(mix);
    }
}

fn run_hover_legacy_crowd(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0xA5A7_0001);
    let hulls = build_test_registry();
    let tank = hulls.get("tank").expect("tank");
    let mut bodies: Vec<HullSatBody> = (0..32u32)
        .map(|i| {
            let pos = Vec3::new(
                (rng.f32() * 2.0 - 1.0) * 18.0,
                0.8 + rng.f32() * 2.5,
                (rng.f32() * 2.0 - 1.0) * 18.0,
            );
            let rot = rand_basis(&mut rng);
            let moving = !i.is_multiple_of(8);
            let foot = moving && i.is_multiple_of(7);
            let (shape, hull_key) = if foot {
                (ColliderShape::Sphere { radius: 0.5 }, None)
            } else {
                match i % 3 {
                    0 => (
                        ColliderShape::Hull {
                            centre: tank.centre,
                            radius: tank.radius,
                            wall: 1.5,
                        },
                        Some("tank".to_owned()),
                    ),
                    1 => (
                        ColliderShape::Box {
                            centre: [0.0, 0.5, 0.0],
                            half: [1.5, 1.0, 2.2],
                        },
                        None,
                    ),
                    _ => (ColliderShape::Sphere { radius: 2.0 }, None),
                }
            };
            let meta = HullSatMeta {
                hull_key,
                team: (i % 3) as u8,
                aloft: moving && !foot && i.is_multiple_of(11),
                slippery: foot,
                foot,
                graced: moving && !foot && i.is_multiple_of(13),
                ..HullSatMeta::default()
            };
            let mass = if foot { 200.0 } else { 800.0 + i as f32 * 80.0 };
            let mut b = HullSatBody::new(id(i + 1), pos, rot, shape, mass, moving, meta);
            if moving {
                b.velocity = rand_vec(&mut rng, 22.0);
            }
            b
        })
        .collect();

    let params = HullSatParams::hover_legacy();
    let statics = ArenaStatics {
        bounds: [-40.0, 40.0, -40.0, 40.0],
        floor: 0.0,
    };
    let mut solver = HullSatSolver::new();
    let mut events = Vec::new();
    let mut mix = Mix::new_raw(TAG ^ 1);
    let dt = params.dt;

    for tick in 0..90u64 {
        for b in bodies.iter_mut().filter(|b| b.moving) {
            let pull = Vec3::new(-b.position.x, 0.0, -b.position.z).scale(0.9 * dt);
            b.velocity = b.velocity + pull - Vec3::new(0.0, 9.8 * dt, 0.0);
            b.start = b.position;
            b.position += b.velocity.scale(dt);
        }
        events.clear();
        let stats = solver
            .solve(
                HullSatWorld {
                    bodies: &mut bodies,
                    hulls: &hulls,
                    statics: &statics,
                    tick,
                    allow: None,
                },
                &params,
                &mut events,
            )
            .expect("infallible");
        mix_step(&mut mix, &stats, &solver, &bodies);
    }
    solver.hash_into(&mut mix);
    mix.finish()
}

fn run_swept_and_landing(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let hulls = build_test_registry();
    let tank = hulls.get("tank").expect("tank");
    let wall = hulls.get("thin_wall").expect("wall");

    let mut params = HullSatParams::hover_legacy();
    params.impact_damage.hover_landing_damage = true;
    params.impact_damage.score_floor_clamp = true;

    let mut bodies = vec![
        // Fast hull sweeping into thin static wall.
        {
            let mut b = HullSatBody::new(
                id(1),
                Vec3::new(0.0, 1.2, -3.5),
                Basis3::IDENTITY,
                ColliderShape::Hull {
                    centre: tank.centre,
                    radius: tank.radius,
                    wall: 1.5,
                },
                1500.0,
                true,
                HullSatMeta::default().with_hull_key("tank").with_team(1),
            );
            b.velocity = Vec3::new(3.0, 0.0, 110.0);
            b
        },
        // Thin static wall.
        HullSatBody::new(
            id(2),
            Vec3::new(0.0, 0.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Hull {
                centre: wall.centre,
                radius: wall.radius,
                wall: 0.2,
            },
            1500.0,
            false,
            HullSatMeta::default().with_hull_key("thin_wall").with_team(2),
        ),
        // Falling craft landing vertically onto a fixed building roof.
        {
            let mut b = HullSatBody::new(
                id(3),
                Vec3::new(30.0, 11.0, 0.0),
                Basis3::IDENTITY,
                ColliderShape::Sphere { radius: 2.0 },
                1500.0,
                true,
                HullSatMeta::default().with_team(1).with_aloft(true),
            );
            b.velocity = Vec3::new(2.0, -32.0, 0.0);
            b
        },
        // Fixed roof building.
        HullSatBody::new(
            id(4),
            Vec3::new(30.0, 0.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Box {
                centre: [0.0, 4.0, 0.0],
                half: [6.0, 4.0, 6.0],
            },
            1500.0,
            false,
            HullSatMeta::default().with_team(2),
        ),
        // Craft dropping straight onto the static floor (triggers score_floor_clamp hard landing).
        {
            let mut b = HullSatBody::new(
                id(5),
                Vec3::new(-30.0, 2.0, 0.0),
                Basis3::IDENTITY,
                ColliderShape::Sphere { radius: 1.5 },
                1500.0,
                true,
                HullSatMeta::default().with_team(1),
            );
            b.velocity = Vec3::new(0.0, -28.0, 0.0);
            b
        },
    ];

    let statics = ArenaStatics {
        bounds: [-100.0, 100.0, -100.0, 100.0],
        floor: 0.0,
    };
    let mut solver = HullSatSolver::new();
    let mut events = Vec::new();
    let mut mix = Mix::new_raw(TAG ^ 2);
    let dt = params.dt;

    for tick in 0..60u64 {
        for b in bodies.iter_mut().filter(|b| b.moving) {
            b.velocity.y -= 9.8 * dt;
            b.start = b.position;
            b.position += b.velocity.scale(dt);
        }
        events.clear();
        let stats = solver
            .solve(
                HullSatWorld {
                    bodies: &mut bodies,
                    hulls: &hulls,
                    statics: &statics,
                    tick,
                    allow: None,
                },
                &params,
                &mut events,
            )
            .expect("infallible");
        mix_step(&mut mix, &stats, &solver, &bodies);
    }
    // Also verify the wall stopped body 1 on the -z side (did not tunnel past z = 0).
    assert!(
        bodies[0].position.z < 0.0,
        "body 1 tunneled: {:?}",
        bodies[0].position
    );
    solver.hash_into(&mut mix);
    mix.finish()
}

fn run_observed_relief(mode: Mode, rollback_at: Option<u64>) -> u64 {
    let _fp = mode.enter_step();
    let hulls = build_test_registry();
    let wall = hulls.get("thin_wall").expect("wall");
    let params = HullSatParams::hover_observed();

    let mut bodies = vec![
        {
            let mut b = HullSatBody::new(
                id(1),
                Vec3::new(0.0, 1.5, -2.5),
                Basis3::IDENTITY,
                ColliderShape::Sphere { radius: 1.5 },
                1500.0,
                true,
                HullSatMeta::default().with_team(1),
            );
            b.velocity = Vec3::new(0.0, 0.0, 35.0);
            b
        },
        HullSatBody::new(
            id(2),
            Vec3::new(0.0, 0.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Hull {
                centre: wall.centre,
                radius: wall.radius,
                wall: 0.2,
            },
            1500.0,
            false,
            HullSatMeta::default().with_hull_key("thin_wall").with_team(2),
        ),
        HullSatBody::new(
            id(3),
            Vec3::new(0.0, 0.0, -6.0),
            Basis3::IDENTITY,
            ColliderShape::Hull {
                centre: wall.centre,
                radius: wall.radius,
                wall: 0.2,
            },
            1500.0,
            false,
            HullSatMeta::default().with_hull_key("thin_wall").with_team(2),
        ),
    ];

    let statics = ArenaStatics {
        bounds: [-50.0, 50.0, -50.0, 50.0],
        floor: 0.0,
    };
    let mut solver = HullSatSolver::new();
    let mut events = Vec::new();
    let mut mix = Mix::new_raw(TAG ^ 3);
    let dt = params.dt;

    for tick in 0..60u64 {
        if rollback_at == Some(tick) {
            let s_bytes = state::snapshot(&solver, tick).expect("snapshot solver");
            let p_bytes = state::snapshot(&params, tick).expect("snapshot params");
            let (_, restored_solver) = state::restore::<HullSatSolver>(&s_bytes).expect("restore solver");
            let (_, restored_params) = state::restore::<HullSatParams>(&p_bytes).expect("restore params");
            assert_eq!(restored_params, params);
            assert_eq!(restored_solver.contact_memory(), solver.contact_memory());
            solver = restored_solver;
            for b in &mut bodies {
                let b_bytes = state::snapshot(b, tick).expect("snapshot body");
                let (_, restored_b) = state::restore::<HullSatBody>(&b_bytes).expect("restore body");
                // `lo`/`hi` are derived per-step AABB scratch; compare persistent state via hash.
                let mut m1 = Mix::new_raw(TAG);
                restored_b.hash_into(&mut m1);
                let mut m2 = Mix::new_raw(TAG);
                b.hash_into(&mut m2);
                assert_eq!(m1.finish(), m2.finish());
                *b = restored_b;
            }
        }
        for b in bodies.iter_mut().filter(|b| b.moving) {
            // Oscillate between the two walls so repeated-hit relief engages multiple times.
            b.velocity.z += if tick < 30 { 25.0 * dt } else { -25.0 * dt };
            b.start = b.position;
            b.position += b.velocity.scale(dt);
        }
        events.clear();
        let stats = solver
            .solve(
                HullSatWorld {
                    bodies: &mut bodies,
                    hulls: &hulls,
                    statics: &statics,
                    tick,
                    allow: None,
                },
                &params,
                &mut events,
            )
            .expect("infallible");
        mix_step(&mut mix, &stats, &solver, &bodies);
    }
    solver.hash_into(&mut mix);
    mix.finish()
}

fn check_golden(name: &str, strict: u64, fast: u64, locked: u64) {
    println!("PLATFORM LEGS: {name} 0x{strict:016x}");
    assert_eq!(strict, fast, "{name}: Strict and Fast diverged");
    assert_eq!(
        strict, locked,
        "{name} moved: got 0x{strict:016x}, expected 0x{locked:016x}"
    );
}

#[test]
fn hull_sat_hover_legacy_crowd_golden() {
    let strict = run_hover_legacy_crowd(Mode::Strict);
    let fast = run_hover_legacy_crowd(Mode::Fast);
    check_golden(
        "hull_sat_hover_legacy_crowd_golden",
        strict,
        fast,
        LOCKED_HOVER_LEGACY_CROWD,
    );
}

#[test]
fn hull_sat_swept_and_vertical_landing_golden() {
    let strict = run_swept_and_landing(Mode::Strict);
    let fast = run_swept_and_landing(Mode::Fast);
    check_golden(
        "hull_sat_swept_and_vertical_landing_golden",
        strict,
        fast,
        LOCKED_SWEPT_AND_LANDING,
    );
}

#[test]
fn hull_sat_observed_relief_and_rollback_golden() {
    let strict = run_observed_relief(Mode::Strict, None);
    let fast = run_observed_relief(Mode::Fast, None);
    let rolled = run_observed_relief(Mode::Strict, Some(25));
    assert_eq!(strict, rolled, "rollback restore diverged from continuous run");
    check_golden(
        "hull_sat_observed_relief_and_rollback_golden",
        strict,
        fast,
        LOCKED_OBSERVED_RELIEF,
    );
}

#[test]
fn per_part_hull_magic_import_and_hostile_bytes() {
    let hp = HullParams::default();
    let a = box_corners([-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]);
    let b = box_corners([2.0, 0.0, -0.5], [3.5, 1.0, 0.5]);
    let model = CollisionModel::from_part_points(&[("hull", &a), ("wing", &b)], &hp).expect("model");
    let custom_magic = *b"CUSTHUL1";
    let bytes = model.encode_with_magic(&custom_magic).expect("encode custom");
    assert_eq!(&bytes[..8], &custom_magic);

    // Canonical decode refuses foreign magic; decode_with_magic accepts exact header.
    assert_eq!(CollisionModel::decode(&bytes), Err(DecodeError::Invalid("magic")));
    let decoded = CollisionModel::decode_with_magic(&bytes, &custom_magic).expect("decode custom");
    assert_eq!(decoded, model);
    assert_eq!(
        decoded.fingerprint().expect("fp"),
        model.fingerprint().expect("fp")
    );

    // Canonical version mismatch diagnostic is preserved for RGCOLM.. headers.
    let mut bad_ver = model.encode().expect("canonical");
    bad_ver[7] = b'9';
    let err = CollisionModel::decode(&bad_ver).expect_err("version error");
    assert!(err.to_string().contains("version"), "{err}");

    // Truncated, trailing, and hostile u32::MAX counts fail cleanly.
    assert_eq!(
        CollisionModel::decode_with_magic(&bytes[..bytes.len() - 1], &custom_magic),
        Err(DecodeError::Truncated)
    );
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(
        CollisionModel::decode_with_magic(&trailing, &custom_magic),
        Err(DecodeError::Invalid("trailing bytes"))
    );
    let mut hostile = custom_magic.to_vec();
    hostile.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        CollisionModel::decode_with_magic(&hostile, &custom_magic),
        Err(DecodeError::Truncated)
    );

    // Registry import helpers preserve case-insensitive lookup.
    let mut reg = HullRegistry::new();
    reg.import_with_magic("ScoutTank", &bytes, &custom_magic)
        .expect("import");
    assert_eq!(reg.get("scouttank"), Some(&model));
    assert_eq!(reg.get("SCOUTTANK"), Some(&model));
    let built = reg
        .import_part_points("Turret", &[("base", &a)], &hp)
        .expect("from points");
    assert_eq!(built.parts.len(), 1);
    assert_eq!(reg.get("turret").map(|m| m.parts.len()), Some(1));
    assert_eq!(
        reg.import_canonical("Canonical", &model.encode().expect("enc"))
            .expect("canon"),
        None
    );
    assert_eq!(&bytes[..8], &custom_magic);
    assert_ne!(&custom_magic, MAGIC);
}

#[test]
fn impact_damage_curves_ram_terrain_hard_landing_and_allow_hook() {
    let quad = ImpactDamageParams::hover_quadratic();
    assert_eq!(quad.eval_moving_contact(0.0), 0.0);
    assert_eq!(quad.eval_moving_contact(20.0), 15.0);
    assert_eq!(quad.eval_static_contact(4.99), 0.0);
    assert_eq!(quad.eval_static_contact(5.0), 1.0);
    assert_eq!(quad.eval_static_contact(20.0), 22.0);
    assert_eq!(quad.eval_static_contact(30.0), 50.0);
    assert_eq!(quad.eval_foot_contact(1.0), 0.0);
    assert_eq!(quad.eval_foot_contact(20.0), 150.0);
    // Hover landing damage defaults to false while recording speed.
    assert_eq!(quad.eval_hard_landing(35.0, 0.0), 0.0);

    let mut quad_land = quad;
    quad_land.hover_landing_damage = true;
    assert_eq!(quad_land.eval_hard_landing(30.0, 0.0), 50.0);
    assert_eq!(quad_land.eval_hard_landing(25.0, 25.05), 0.0);
    assert_eq!(quad_land.eval_terrain_hit(20.0, 25.0), 0.0);
    assert_eq!(quad_land.eval_terrain_hit(30.0, 25.0), 50.0);

    let lin = ImpactDamageParams::linear_thresholds();
    assert_eq!(lin.eval_moving_contact(24.0), 0.0);
    assert_eq!(lin.eval_moving_contact(40.0), 45.0);
    assert_eq!(lin.eval_terrain_hit(20.0, 0.0), 0.0);
    assert_eq!(lin.eval_terrain_hit(25.0, 0.0), 100.0);
    let mut lin_land = lin;
    lin_land.hover_landing_damage = true;
    assert_eq!(lin_land.eval_hard_landing(30.0, 0.0), 0.0);
    assert_eq!(lin_land.eval_hard_landing(35.0, 0.0), 100.0);

    // Record ground impacts directly onto HullSatSolver.
    let mut solver = HullSatSolver::new();
    assert_eq!(
        solver.record_ground_impact(id(7), GroundImpactKind::HardLanding, 32.0, 0.0, &quad),
        0.0
    );
    assert_eq!(solver.last_stats().impacts.max_landing_speed, 32.0);
    assert_eq!(solver.last_stats().impacts.landings, 0);
    assert_eq!(
        solver.record_ground_impact(id(7), GroundImpactKind::HardLanding, 30.0, 0.0, &quad_land),
        50.0
    );
    assert_eq!(solver.last_stats().impacts.landings, 1);
    assert_eq!(solver.damages().len(), 1);
    assert_eq!(solver.damages()[0].kind, ImpactDamageKind::HardLanding);

    // Custom allow hook suppresses exempted pairs.
    let hulls = HullRegistry::new();
    let mut bodies = [
        HullSatBody::new(
            id(1),
            Vec3::new(0.0, 1.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Sphere { radius: 2.0 },
            1500.0,
            true,
            HullSatMeta::default(),
        ),
        HullSatBody::new(
            id(2),
            Vec3::new(1.0, 1.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Sphere { radius: 2.0 },
            1500.0,
            true,
            HullSatMeta::default(),
        ),
    ];
    let mut deny_all = |_a: &HullSatBody, _b: &HullSatBody| false;
    let mut events = Vec::new();
    let stats = solver
        .solve(
            HullSatWorld {
                bodies: &mut bodies,
                hulls: &hulls,
                statics: &regia_phys_core::collide::NoStatics,
                tick: 1,
                allow: Some(&mut deny_all),
            },
            &HullSatParams::hover_legacy(),
            &mut events,
        )
        .expect("solve");
    assert_eq!(stats.collision.pairs, 0);
    assert!(events.is_empty());
    assert_eq!(bodies[0].position.x, 0.0);
    assert_eq!(bodies[1].position.x, 1.0);
}

#[test]
fn swept_face_slack_helper_matches_zero_default_and_handles_boundary() {
    let mut pool = regia_phys_core::collide::GeomPool::new();
    let part =
        regia_phys_core::collide::pool::box_part_in(&Basis3::IDENTITY, [0.0; 3], [1.0, 1.0, 1.0], &mut pool);
    let geom_box = regia_phys_core::collide::Geom::parts(vec![part]);
    let geom_sphere = regia_phys_core::collide::Geom::Sphere {
        offset: Vec3::ZERO,
        radius: 0.5,
    };
    let a = Swept {
        start: Vec3::new(0.0, 0.0, -4.0),
        position: Vec3::new(0.0, 0.0, 4.0),
        geom: &geom_sphere,
        skip_in: None,
    };
    let b = Swept {
        start: Vec3::ZERO,
        position: Vec3::ZERO,
        geom: &geom_box,
        skip_in: None,
    };
    let mut sup1 = regia_phys_core::collide::Supports::default();
    let mut sup2 = regia_phys_core::collide::Supports::default();
    let sp = SweepParams::REGIA;
    let r1 = swept_contact(&a, &b, &mut sup1, &sp);
    let r2 = swept_contact_with_face_slack(&a, &b, &mut sup2, &sp, 0.0);
    assert_eq!(r1, r2);
    assert!(r1.is_some());

    // Verify EnergySafe vs Legacy rule stays selectable on HullSatParams.
    let mut p = HullSatParams::default();
    assert_eq!(p.step.response.rule, ResponseRule::EnergySafe);
    p.impact_damage.moving_contact = ImpactDamageCurve::None;
    assert_eq!(p.impact_damage.eval_moving_contact(50.0), 0.0);
}
