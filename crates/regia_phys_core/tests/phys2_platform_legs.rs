// SPDX-License-Identifier: MPL-2.0
//! `phys_v2` per-platform determinism legs (ADR-15073): four small, deterministic scenes, each
//! hashed under four execution configurations and printed as parseable lines, so platform checks run the
//! one test binary on x86_64 Linux, Windows, the Steam Deck, macOS aarch64 and Android aarch64 and
//! compare the digests bit for bit.
//!
//! The five scenes:
//!
//! | Test | What it exercises |
//! |---|---|
//! | `many_bodies_four_zones_fixed_digest` | 500 unit boxes in a 10×10×5 grid, four constant force zones applied every step, folded state hash over 240 steps |
//! | `world_snapshot_byte_identity_digest` | a mixed box/sphere/capsule scene snapshotted at step 30: the FNV-1a of the framed snapshot bytes |
//! | `ragdoll_pile_fixed_digest` | six humanoid ragdolls piled two deep, the state hash after 60 steps |
//! | `wagon_fixed_digest` | a Box3D wagon trotting with a steering switch, the world+wagon mixed hash after 120 steps |
//! | `planar_2d_mixed_fixed_digest` | a planar 2D mixed-shape scene (chunked ghost outlines, boxes, circle, capsule, convex/concave polygons, revolute + prismatic joints): folded state hash and framed snapshot FNV-1a at step 120 (ADR-15739) |
//!
//! Each scene prints Strict, scalar-width Fast, native-width Fast and native-width Fast with
//! scalar SAT before asserting parity, positive Fast wide-row counts in contact scenes and the
//! unchanged Strict pin. The wagon uses suspension constraints and has no contact rows in this run.
//! A native-width-only mismatch isolates the wide SAT; a mismatch with scalar SAT also enabled
//! implicates the solver path. Row counts accumulate over the scene, including frames before sleep.
//!
//! Run the one binary: `cargo test -p regia_phys_core --test phys2_platform_legs -- --nocapture`.
//! The parseable lines are the `PHYS2_LEG` prefix; compare them across targets.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/threads.rs"]
mod threads;

use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::joint::{JointDef, JointProfile, PrismaticJointDef, RevoluteJointDef};
use regia_phys_core::linalg::{Quaternion, Transform};
use regia_phys_core::ragdoll::RagdollSettings;
use regia_phys_core::snap;
use regia_phys_core::vehicle::{Wagon, WagonDef, WagonGait, WagonInput};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, DEFAULT_PLANAR_SLAB, ExecConfig, Material, Mode, PlanarChain, PlanarDef,
    Shape, ShapeDef, SimdWidth, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Prefix of every parseable line this binary prints.
const LEG_PREFIX: &str = "PHYS2_LEG";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Digest {
    hash: u64,
    snapshot: Option<(u64, usize)>,
}

#[derive(Default)]
struct Rows {
    wide: usize,
    scalar: usize,
}

impl Rows {
    fn record(&mut self, world: &World) {
        let stats = world.last_solve_stats();
        self.wide += stats.wide_rows;
        self.scalar += stats.scalar_rows;
    }

    fn finish(self, hash: u64) -> LegResult {
        LegResult {
            digest: Digest { hash, snapshot: None },
            rows: self,
        }
    }
}

struct LegResult {
    digest: Digest,
    rows: Rows,
}

/// Print every configuration before checking any result, including a mismatched Fast digest.
fn check_legs(scene: &str, run: fn(Mode, ExecConfig) -> LegResult, pin: Digest, has_contacts: bool) {
    let scalar = ExecConfig {
        wide_solver: true,
        worker_count: 1,
        simd_width: SimdWidth::Scalar4,
        force_scalar_sat: false,
        ..ExecConfig::default()
    };
    let native = ExecConfig {
        simd_width: SimdWidth::Auto,
        worker_count: if cfg!(feature = "parallel") { 4 } else { 1 },
        ..scalar
    };
    let variants = [
        ("strict", Mode::Strict, scalar),
        ("fast_scalar", Mode::Fast, scalar),
        ("fast_native", Mode::Fast, native),
        (
            "fast_native_scalar_sat",
            Mode::Fast,
            ExecConfig {
                force_scalar_sat: true,
                ..native
            },
        ),
    ];
    let results = variants.map(|(_, mode, exec)| run(mode, exec));
    for ((name, _, exec), result) in variants.iter().zip(&results) {
        let snapshot = result
            .digest
            .snapshot
            .map_or_else(String::new, |(fnv, len)| format!(" fnv={fnv:#018x} len={len}"));
        println!(
            "{LEG_PREFIX} {scene} variant={name} hash={:#018x}{snapshot} wide_rows={} scalar_rows={} workers={}",
            result.digest.hash, result.rows.wide, result.rows.scalar, exec.worker_count,
        );
    }
    let repeated = run(Mode::Strict, scalar);
    assert_eq!(results[0].digest, repeated.digest, "two Strict runs diverged");
    assert_eq!(
        results[0].rows.wide + results[0].rows.scalar > 0,
        has_contacts,
        "{scene}: unexpected contact coverage"
    );
    for ((name, mode, _), result) in variants.iter().zip(&results) {
        if *mode == Mode::Fast && has_contacts {
            assert!(
                result.rows.wide > 0,
                "{scene}/{name}: no contact rows used the wide solver"
            );
        }
        assert_eq!(
            result.digest, results[0].digest,
            "{scene}/{name}: Fast diverged from Strict"
        );
        assert_eq!(result.digest, pin, "{scene}/{name}: golden moved");
    }
}

/// Builds a world in `mode` with a ground half-space, no sleep until the scene says otherwise.
fn world_with_ground(mode: Mode, exec: ExecConfig, enable_sleep: bool) -> World {
    threads::register();
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep,
        ..WorldDef::default()
    });
    world.set_exec_config(exec);
    world
}

/// Adds the y=0 ground plane and returns its id.
fn ground(world: &mut World) -> BodyId {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("ground")
}

/// The four constant forces applied to four XZ quadrants (no transcendental in the setup).
fn zone_force(x: f32, z: f32) -> Vec3 {
    match (x < 0.0, z < 0.0) {
        (true, true) => Vec3::new(2.0, 0.0, 0.0),
        (true, false) => Vec3::new(0.0, 1.5, 0.0),
        (false, true) => Vec3::new(0.0, 0.0, -2.0),
        (false, false) => Vec3::new(-2.0, 0.0, 0.0),
    }
}

// ---------------------------------------------------------------------------
// Scene 1: 500 bodies, four force zones
// ---------------------------------------------------------------------------

/// 500 dynamic unit boxes in a 10×10×5 grid, four constant force zones, 240 steps; folds every
/// step's [`StateHash`] (FNV-style) so the digest covers the whole run.
fn run_many_bodies(mode: Mode, exec: ExecConfig) -> LegResult {
    let mut world = world_with_ground(mode, exec, true);
    ground(&mut world);
    let half = 0.3;
    let mut ids = Vec::with_capacity(500);
    for i in 0..10 {
        for j in 0..10 {
            for k in 0..5 {
                let x = i as f32 * 1.5 - 7.0;
                let y = half + k as f32 * (2.0 * half + 0.01);
                let z = j as f32 * 1.5 - 7.0;
                let id = world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(x, y, z),
                        ShapeDef::new(Shape::cuboid(half, half, half)),
                    ))
                    .expect("grid box");
                ids.push(id);
            }
        }
    }
    let mut rows = Rows::default();
    let mut fold = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..240 {
        for &id in &ids {
            let p = world.position(id);
            world.apply_force(id, zone_force(p.x, p.z), p, false);
        }
        world.step(DT);
        rows.record(&world);
        fold ^= world.state_hash();
        fold = fold.wrapping_mul(0x0000_0100_0000_01b3);
    }
    rows.finish(fold)
}

#[test]
fn many_bodies_four_zones_fixed_digest() {
    check_legs(
        "many_bodies_four_zones",
        run_many_bodies,
        Digest {
            hash: 0x91c6_abc5_c519_0727,
            snapshot: None,
        },
        true,
    );
}

// ---------------------------------------------------------------------------
// Scene 2: world snapshot byte identity
// ---------------------------------------------------------------------------

/// The small mixed-shape scene snapshot at step 30.
fn snapshot_scene(mode: Mode, exec: ExecConfig) -> World {
    let mut world = world_with_ground(mode, exec, true);
    ground(&mut world);
    let mut box_shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
    box_shape.density = 1000.0;
    box_shape.material.friction = 0.6;
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5, 0.0),
            box_shape.clone(),
        ))
        .expect("lower box");
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.05, 1.5, 0.0),
            box_shape,
        ))
        .expect("upper box");
    let mut sph = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4));
    sph.material.rolling_resistance = 0.15;
    let mut sph_def = BodyDef::new(BodyType::Dynamic, Vec3::new(-1.4, 0.4, 0.0), sph);
    sph_def.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    world.create_body(&sph_def).expect("rolling sphere");
    let cap = ShapeDef::new(Shape::capsule(
        Vec3::new(0.0, -0.3, 0.0),
        Vec3::new(0.0, 0.3, 0.0),
        0.25,
    ));
    world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(1.2, 0.7, 0.2), cap))
        .expect("capsule");
    world
}

/// The FNV-1a of the framed snapshot bytes and the state hash, at step 30.
fn run_snapshot(mode: Mode, exec: ExecConfig) -> LegResult {
    let mut world = snapshot_scene(mode, exec);
    let mut rows = Rows::default();
    for _ in 0..30 {
        world.step(DT);
        rows.record(&world);
    }
    let bytes = world.save_snapshot().expect("save snapshot");
    LegResult {
        digest: Digest {
            hash: world.state_hash(),
            snapshot: Some((snap::fnv1a(&bytes), bytes.len())),
        },
        rows,
    }
}

#[test]
fn world_snapshot_byte_identity_digest() {
    check_legs(
        "world_snapshot_byte_identity",
        run_snapshot,
        Digest {
            hash: 0x8dd5_0422_192e_1494,
            snapshot: Some((0x6586_cc16_b4ca_69fd, 5708)),
        },
        true,
    );
}

// ---------------------------------------------------------------------------
// Scene 3: ragdoll pile
// ---------------------------------------------------------------------------

/// Six humanoid ragdolls piled two deep (3×2 footprint × 2 layers) on the ground; 60 steps.
fn run_ragdoll_pile(mode: Mode, exec: ExecConfig) -> LegResult {
    let profile = JointProfile::JOINT_HEAVY;
    let mut world = world_with_ground(mode, exec, true);
    let mut ground_shape = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    ground_shape.material.friction = 0.75;
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground_shape))
        .expect("ground");
    for idx in 0..6 {
        let layer = idx / 3;
        let slot = idx % 3;
        let stagger = if layer % 2 == 1 { 0.35 } else { 0.0 };
        let origin = Vec3::new((slot as f32 - 1.0) * 1.4 + stagger, 0.5 + layer as f32 * 2.0, 0.0);
        let settings = RagdollSettings::humanoid(origin, profile);
        settings
            .create_ragdoll(&mut world, idx as u32)
            .expect("pile ragdoll");
    }
    let mut rows = Rows::default();
    for _ in 0..60 {
        world.step_with_math(DT, &PinnedLibm);
        rows.record(&world);
    }
    rows.finish(world.state_hash())
}

#[test]
fn ragdoll_pile_fixed_digest() {
    check_legs(
        "ragdoll_pile",
        run_ragdoll_pile,
        Digest {
            hash: 0xe479_3082_cb00_4fb8,
            snapshot: None,
        },
        true,
    );
}

// ---------------------------------------------------------------------------
// Scene 4: wagon
// ---------------------------------------------------------------------------

/// A wagon on flat ground, trotting with a steering switch at step 60; the world+wagon mixed
/// hash after 120 steps.
fn run_wagon(mode: Mode, exec: ExecConfig) -> LegResult {
    let math = PinnedLibm;
    let mut world = world_with_ground(mode, exec, true);
    let ground_shape = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground_shape))
        .expect("ground");
    let def = WagonDef {
        position: Vec3::new(0.0, 0.1, 0.0),
        ..WagonDef::default()
    };
    let mut wagon = Wagon::create(&mut world, &def, &math).expect("wagon");
    let mut rows = Rows::default();
    for i in 0..120 {
        let input = WagonInput {
            gait: WagonGait::Trot,
            steer: if i < 60 { 0.05 } else { -0.05 },
            brake: false,
        };
        wagon.step(&mut world, input, DT, &math);
        rows.record(&world);
    }
    let mut m = Mix::new(u64::from_le_bytes(*b"PHYS2WAG"));
    world.hash_into(&mut m);
    wagon.hash_into(&mut m);
    rows.finish(m.finish())
}

#[test]
fn wagon_fixed_digest() {
    check_legs(
        "wagon",
        run_wagon,
        Digest {
            hash: 0x8386_6648_9227_229d,
            snapshot: None,
        },
        false,
    );
}

// ---------------------------------------------------------------------------
// Scene 5: planar 2D mixed shapes + ghost outlines + joints + snapshot
// ---------------------------------------------------------------------------

/// Planar 2D scene: two ghost-stitched static outline floor chunks, a 4-box stack, rolling circle,
/// capsule, convex pentagon, concave L-polygon, revolute hinge, and prismatic slider; folded state
/// hash over 120 steps plus the FNV-1a of the framed snapshot at step 120 (ADR-15739).
fn run_planar_2d_mixed(mode: Mode, exec: ExecConfig) -> LegResult {
    let slab = DEFAULT_PLANAR_SLAB;
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -9.81, 0.0),
        mode,
        enable_sleep: true,
        planar: Some(PlanarDef::new(slab)),
        ..WorldDef::default()
    });
    world.set_exec_config(exec);

    // Two ghost-stitched floor chunks meeting at x = 0 (solid on left of directed edge -> +Y up).
    let left_chain = PlanarChain::open(vec![[0.0, 0.0], [-4.0, 0.0], [-8.0, 0.0], [-12.0, 0.0]])
        .with_ghosts(Some([4.0, 0.0]), None);
    let right_chain = PlanarChain::open(vec![[12.0, 0.0], [8.0, 0.0], [4.0, 0.0], [0.0, 0.0]])
        .with_ghosts(None, Some([-4.0, 0.0]));
    for chain in [left_chain, right_chain] {
        let mut sdef = ShapeDef::new(Shape::planar_outline(&[chain], slab).expect("floor outline"));
        sdef.material = Material {
            friction: 0.5,
            restitution: 0.0,
            ..Material::default()
        };
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, sdef))
            .expect("floor chunk");
    }

    // 4-box stack across the chunk seam.
    for i in 0..4 {
        let mut sdef = ShapeDef::new(Shape::planar_box(0.45, 0.45, slab).expect("box"));
        sdef.material.friction = 0.5;
        let x = if i % 2 == 0 { 0.02 } else { -0.02 };
        let y = 0.5 + i as f32 * 0.95;
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, 0.0), sdef))
            .expect("stack box");
    }

    // Rolling circle crossing the chunk seam.
    let mut circle_sdef = ShapeDef::new(Shape::planar_circle([0.0, 0.0], 0.4));
    circle_sdef.material.friction = 0.3;
    let mut circle_def = BodyDef::new(BodyType::Dynamic, Vec3::new(-3.0, 0.6, 0.0), circle_sdef);
    circle_def.linear_velocity = Vec3::new(4.5, 0.0, 0.0);
    world.create_body(&circle_def).expect("rolling circle");

    // Capsule + convex pentagon + concave L-polygon.
    let cap_sdef = ShapeDef::new(Shape::planar_capsule([0.0, -0.3], [0.0, 0.3], 0.25));
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(3.0, 1.5, 0.0),
            cap_sdef,
        ))
        .expect("capsule");

    let pentagon = [[-0.4, -0.3], [0.4, -0.3], [0.5, 0.1], [0.0, 0.45], [-0.5, 0.1]];
    let poly_sdef = ShapeDef::new(Shape::planar_polygon(&pentagon, slab).expect("pentagon"));
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(5.0, 1.8, 0.0),
            poly_sdef,
        ))
        .expect("pentagon");

    let l_poly = [
        [-0.5, -0.5],
        [0.5, -0.5],
        [0.5, 0.0],
        [0.0, 0.0],
        [0.0, 0.5],
        [-0.5, 0.5],
    ];
    let concave_sdef = ShapeDef::new(Shape::planar_concave_polygon(&l_poly, slab).expect("concave"));
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(7.0, 2.0, 0.0),
            concave_sdef,
        ))
        .expect("concave");

    // Revolute pendulum + prismatic slider.
    let anchor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(-7.0, 4.0, 0.0),
            ShapeDef::new(Shape::planar_box(0.2, 0.2, slab).expect("anchor")),
        ))
        .expect("anchor");
    let arm = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-5.8, 4.0, 0.0),
            ShapeDef::new(Shape::planar_box(0.6, 0.15, slab).expect("arm")),
        ))
        .expect("arm");
    let rev_def = RevoluteJointDef {
        base: JointDef {
            local_frame_a: Transform::new(Vec3::ZERO, Quaternion::IDENTITY),
            local_frame_b: Transform::new(Vec3::new(-1.2, 0.0, 0.0), Quaternion::IDENTITY),
            ..JointDef::default()
        },
        enable_limit: true,
        lower_angle: -1.5,
        upper_angle: 1.5,
        ..RevoluteJointDef::default()
    };
    world
        .create_revolute_joint(anchor, arm, &rev_def)
        .expect("revolute joint");

    let slider = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-7.0, 2.2, 0.0),
            ShapeDef::new(Shape::planar_box(0.3, 0.3, slab).expect("slider")),
        ))
        .expect("slider");
    let pris_def = PrismaticJointDef {
        base: JointDef {
            local_frame_a: Transform::new(Vec3::new(0.0, -1.8, 0.0), Quaternion::IDENTITY),
            local_frame_b: Transform::IDENTITY,
            ..JointDef::default()
        },
        enable_limit: true,
        lower_translation: -1.0,
        upper_translation: 1.0,
        enable_spring: true,
        hertz: 3.0,
        damping_ratio: 0.4,
        ..PrismaticJointDef::default()
    };
    world
        .create_prismatic_joint(anchor, slider, &pris_def)
        .expect("prismatic joint");

    let mut rows = Rows::default();
    let mut fold = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..120 {
        world.step_with_math(DT, &PinnedLibm);
        rows.record(&world);
        fold ^= world.state_hash();
        fold = fold.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let bytes = world.save_snapshot().expect("save planar snapshot");
    LegResult {
        digest: Digest {
            hash: fold,
            snapshot: Some((snap::fnv1a(&bytes), bytes.len())),
        },
        rows,
    }
}

#[test]
fn planar_2d_mixed_fixed_digest() {
    check_legs(
        "planar_2d_mixed",
        run_planar_2d_mixed,
        Digest {
            // Pinned for the planar path on the contact solver of ADR-15771, ADR-15809 and ADR-15842.
            // The value of ADR-15739 came from the solver before them (ADR-16752).
            hash: 0xd468_a012_5532_725f,
            snapshot: Some((0x4548_002a_cee6_ce0f, 16_737)),
        },
        true,
    );
}
