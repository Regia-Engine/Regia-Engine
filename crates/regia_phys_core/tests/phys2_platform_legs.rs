// SPDX-License-Identifier: MPL-2.0
//! `phys_v2` per-platform determinism legs (ADR-15073): four small, deterministic scenes, each
//! hashed in `Mode::Strict` and printed as one parseable line, so the platform lanes can run the
//! one test binary on x86_64 Linux, Windows, the Steam Deck, macOS aarch64 and Android aarch64 and
//! compare the digests bit for bit.
//!
//! The four scenes:
//!
//! | Test | What it exercises |
//! |---|---|
//! | `many_bodies_four_zones_fixed_digest` | 500 unit boxes in a 10×10×5 grid, four constant force zones applied every step, folded state hash over 240 steps |
//! | `world_snapshot_byte_identity_digest` | a mixed box/sphere/capsule scene snapshotted at step 30: the FNV-1a of the framed snapshot bytes |
//! | `ragdoll_pile_fixed_digest` | six humanoid ragdolls piled two deep, the state hash after 60 steps |
//! | `wagon_fixed_digest` | a Box3D wagon trotting with a steering switch, the world+wagon mixed hash after 120 steps |
//!
//! Each digest is asserted equal between two `Strict` runs and between `Strict` and `Fast`, then
//! against a pinned constant recorded on x86_64 Linux. The pin is the cross-platform golden: every target
//! must print the same value. Every scene pins its step to the scalar reference collider (see
//! [`world_with_ground`]), so `Mode::Fast` runs the same target-independent kernel as `Mode::Strict` and
//! the equality is not left to the architecture-selected wide collider.
//!
//! Run the one binary: `cargo test -p regia_phys_core --test phys2_platform_legs -- --nocapture`.
//! The parseable lines are the `PHYS2_LEG` prefix; compare them across targets.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::joint::JointProfile;
use regia_phys_core::ragdoll::RagdollSettings;
use regia_phys_core::snap;
use regia_phys_core::vehicle::{Wagon, WagonDef, WagonGait, WagonInput};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, ExecConfig, Mode, Shape, ShapeDef, SimdWidth, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Prefix of every parseable line this binary prints.
const LEG_PREFIX: &str = "PHYS2_LEG";

/// Builds a world in `mode` with a ground half-space, no sleep until the scene says otherwise.
fn world_with_ground(mode: Mode, enable_sleep: bool) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep,
        ..WorldDef::default()
    });
    // Pin every scene to the scalar reference collider (`SimdWidth::Scalar4`). The scenes' box
    // bodies are `Shape::Hull`s, so box-box contacts are Hull-Hull pairs that a `Mode::Fast` step
    // would otherwise route through the wide SAT, which `SimdWidth::Auto` dispatch picks per
    // architecture (NEON, AVX2, SSE2). Pinning to scalar makes `Mode::Fast` run the same
    // target-independent kernel as `Mode::Strict`, so the single pinned digest is stable on every
    // platform. `Mode::Strict` ignores execution settings, so this never changes a Strict digest.
    world.set_exec_config(ExecConfig {
        wide_solver: false,
        worker_count: 1,
        simd_width: SimdWidth::Scalar4,
    });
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
fn run_many_bodies(mode: Mode) -> u64 {
    let mut world = world_with_ground(mode, true);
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
    let mut fold = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..240 {
        for &id in &ids {
            let p = world.position(id);
            world.apply_force(id, zone_force(p.x, p.z), p, false);
        }
        world.step(DT);
        fold ^= world.state_hash();
        fold = fold.wrapping_mul(0x0000_0100_0000_01b3);
    }
    fold
}

#[test]
fn many_bodies_four_zones_fixed_digest() {
    let strict = run_many_bodies(Mode::Strict);
    let again = run_many_bodies(Mode::Strict);
    assert_eq!(strict, again, "two Strict runs diverged");
    let fast = run_many_bodies(Mode::Fast);
    assert_eq!(strict, fast, "Fast diverged from Strict");
    println!("{LEG_PREFIX} many_bodies_four_zones hash={strict:#018x}");
    const PIN: u64 = 0xbf4f_8e39_5c27_a26c;
    assert_eq!(strict, PIN, "golden moved: {strict:#018x}");
}

// ---------------------------------------------------------------------------
// Scene 2: world snapshot byte identity
// ---------------------------------------------------------------------------

/// The small mixed-shape scene snapshot at step 30.
fn snapshot_scene(mode: Mode) -> World {
    let mut world = world_with_ground(mode, true);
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
fn run_snapshot(mode: Mode) -> (u64, u64, usize) {
    let mut world = snapshot_scene(mode);
    for _ in 0..30 {
        world.step(DT);
    }
    let bytes = world.save_snapshot().expect("save snapshot");
    (snap::fnv1a(&bytes), world.state_hash(), bytes.len())
}

#[test]
fn world_snapshot_byte_identity_digest() {
    let strict = run_snapshot(Mode::Strict);
    let again = run_snapshot(Mode::Strict);
    assert_eq!(strict, again, "two Strict runs diverged");
    let fast = run_snapshot(Mode::Fast);
    assert_eq!(strict, fast, "Fast diverged from Strict");
    println!(
        "{LEG_PREFIX} world_snapshot_byte_identity fnv={:#018x} hash={:#018x} len={}",
        strict.0, strict.1, strict.2
    );
    const PIN_FNV: u64 = 0x2670_ea60_c6ee_39cd;
    const PIN_HASH: u64 = 0x812f_e9fa_c063_dec6;
    assert_eq!(strict.0, PIN_FNV, "fnv golden moved: {:#018x}", strict.0);
    assert_eq!(strict.1, PIN_HASH, "hash golden moved: {:#018x}", strict.1);
}

// ---------------------------------------------------------------------------
// Scene 3: ragdoll pile
// ---------------------------------------------------------------------------

/// Six humanoid ragdolls piled two deep (3×2 footprint × 2 layers) on the ground; 60 steps.
fn run_ragdoll_pile(mode: Mode) -> u64 {
    let profile = JointProfile::JOINT_HEAVY;
    let mut world = world_with_ground(mode, true);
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
    for _ in 0..60 {
        world.step_with_math(DT, &PinnedLibm);
    }
    world.state_hash()
}

#[test]
fn ragdoll_pile_fixed_digest() {
    let strict = run_ragdoll_pile(Mode::Strict);
    let again = run_ragdoll_pile(Mode::Strict);
    assert_eq!(strict, again, "two Strict runs diverged");
    let fast = run_ragdoll_pile(Mode::Fast);
    assert_eq!(strict, fast, "Fast diverged from Strict");
    println!("{LEG_PREFIX} ragdoll_pile hash={strict:#018x}");
    const PIN: u64 = 0x5fca_4771_7569_7c44;
    assert_eq!(strict, PIN, "golden moved: {strict:#018x}");
}

// ---------------------------------------------------------------------------
// Scene 4: wagon
// ---------------------------------------------------------------------------

/// A wagon on flat ground, trotting with a steering switch at step 60; the world+wagon mixed
/// hash after 120 steps.
fn run_wagon(mode: Mode) -> u64 {
    let math = PinnedLibm;
    let mut world = world_with_ground(mode, true);
    let ground_shape = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground_shape))
        .expect("ground");
    let def = WagonDef {
        position: Vec3::new(0.0, 0.1, 0.0),
        ..WagonDef::default()
    };
    let mut wagon = Wagon::create(&mut world, &def, &math).expect("wagon");
    for i in 0..120 {
        let input = WagonInput {
            gait: WagonGait::Trot,
            steer: if i < 60 { 0.05 } else { -0.05 },
            brake: false,
        };
        wagon.step(&mut world, input, DT, &math);
    }
    let mut m = Mix::new(u64::from_le_bytes(*b"PHYS2WAG"));
    world.hash_into(&mut m);
    wagon.hash_into(&mut m);
    m.finish()
}

#[test]
fn wagon_fixed_digest() {
    let strict = run_wagon(Mode::Strict);
    let again = run_wagon(Mode::Strict);
    assert_eq!(strict, again, "two Strict runs diverged");
    let fast = run_wagon(Mode::Fast);
    assert_eq!(strict, fast, "Fast diverged from Strict");
    println!("{LEG_PREFIX} wagon hash={strict:#018x}");
    const PIN: u64 = 0x8386_6648_9227_229d;
    assert_eq!(strict, PIN, "golden moved: {strict:#018x}");
}
