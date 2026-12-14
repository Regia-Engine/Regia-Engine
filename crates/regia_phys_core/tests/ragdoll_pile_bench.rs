// SPDX-License-Identifier: MPL-2.0
//! Acceptance 4 (A3 bench scene): 30-ragdoll pile on the Soft Step solver.
//!
//! Run the release benchmark with:
//! `cargo test --release -p regia_phys_core --test ragdoll_pile_bench -- --ignored --nocapture --test-threads 1`

use std::time::Instant;

use regia_phys_core::body::{BodyDef, BodyType, Material, ShapeDef};
use regia_phys_core::det_math::{Mode, PinnedLibm};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::StateHash;
use regia_phys_core::joint::JointProfile;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::ragdoll::{Ragdoll, RagdollSettings};
use regia_phys_core::world::{World, WorldDef};

const DT: f32 = 1.0 / 60.0;
const RAGDOLL_COUNT: usize = 30;

/// State hash of the 30-ragdoll pile after 60 steps of `JointProfile::JOINT_HEAVY`.
///
/// ADR-15064. The previous word `0x754a1558b8a5c156` is the scene from before the
/// continuous pass, with world inverse inertia still `R * (I * R^T)`, under the
/// pre-snapshot hash fold. The current solver runs the continuous pass and rotates
/// inertia as `(R * I) * R^T` (ADR-14732). This pin is that state hash, not the
/// ignored wall-clock bench.
const PILE_GOLDEN_60: u64 = 0x7b3f_31bd_78ba_3222;

fn build_pile_scene(mode: Mode, profile: JointProfile) -> (World, Vec<Ragdoll>) {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -9.81, 0.0),
        substeps: profile.substeps as usize,
        mode,
        enable_sleep: true,
        ..WorldDef::default()
    });

    // A shared ground plane catches the five overlapping layers.
    let mut ground_shape = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    ground_shape.material = Material {
        friction: 0.75,
        restitution: 0.0,
        rolling_resistance: 0.0,
        tangent_velocity: Vec3::ZERO,
    };
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground_shape))
        .expect("ground");

    // 3x2 footprint x 5 layers = 30 ragdolls (420 rigid bodies, 390 SwingTwist joints).
    let mut ragdolls = Vec::with_capacity(RAGDOLL_COUNT);
    for idx in 0..RAGDOLL_COUNT {
        let layer = idx / 6;
        let slot = idx % 6;
        let col = slot % 3;
        let row = slot / 3;
        let stagger = if layer % 2 == 1 { 0.35 } else { 0.0 };
        let origin = Vec3::new(
            (col as f32 - 1.0) * 1.4 + stagger,
            0.5 + layer as f32 * 2.0,
            (row as f32 - 0.5) * 1.4 - stagger,
        );
        let settings = RagdollSettings::humanoid(origin, profile);
        let r = settings
            .create_ragdoll(&mut world, idx as u32)
            .expect("spawn pile ragdoll");
        ragdolls.push(r);
    }

    (world, ragdolls)
}

#[test]
fn ragdoll_pile_30_runs_validates_and_matches_fast() {
    let profile = JointProfile::JOINT_HEAVY;
    let (mut strict, ragdolls_s) = build_pile_scene(Mode::Strict, profile);
    let (mut fast, _) = build_pile_scene(Mode::Fast, profile);

    assert_eq!(ragdolls_s.len(), RAGDOLL_COUNT);
    // 1 ground + 30 * 14 parts = 421 bodies; 30 * 13 parent joints = 390 SwingTwist joints.
    assert_eq!(strict.body_count(), 1 + RAGDOLL_COUNT * 14);
    assert!(strict.joint_count() >= RAGDOLL_COUNT * 13);

    for step in 0..60 {
        strict.step_with_math(DT, &PinnedLibm);
        fast.step_with_math(DT, &PinnedLibm);
        assert_eq!(
            strict.state_hash(),
            fast.state_hash(),
            "30-ragdoll pile Fast diverged from Strict at step {step}"
        );
    }
    strict.validate().expect("30-ragdoll pile world invariants");
    for (r_idx, r) in ragdolls_s.iter().enumerate() {
        for &b in r.body_ids() {
            let p = strict.position(b);
            assert!(
                p.is_finite() && p.y > -0.5,
                "ragdoll {r_idx} body {b:?} escaped or went NaN: {p:?}"
            );
        }
    }
    assert_eq!(
        strict.state_hash(),
        PILE_GOLDEN_60,
        "reported pile golden changed"
    );
    println!(
        "PLATFORM LEGS: ragdoll_pile_30_runs_validates_and_matches_fast {:#018x}",
        strict.state_hash()
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn measure_pile(label: &str, profile: JointProfile) {
    let (mut world, ragdolls) = build_pile_scene(Mode::Strict, profile);

    let falling_steps = 120usize;
    let piled_steps = 180usize;

    let t0 = Instant::now();
    for _ in 0..falling_steps {
        world.step_with_math(DT, &PinnedLibm);
    }
    let falling_ms = t0.elapsed().as_secs_f64() * 1000.0 / falling_steps as f64;

    let t1 = Instant::now();
    for _ in 0..piled_steps {
        world.step_with_math(DT, &PinnedLibm);
    }
    let piled_ms = t1.elapsed().as_secs_f64() * 1000.0 / piled_steps as f64;

    let awake_ragdolls = ragdolls.iter().filter(|r| r.is_active(&world)).count();
    println!(
        "30-ragdoll pile [{label}] ({} bodies, {} joints, {} substeps): falling={falling_ms:.3} ms/step, piled={piled_ms:.3} ms/step, touching_contacts={}, awake_bodies={}, awake_ragdolls={awake_ragdolls}/{RAGDOLL_COUNT}, hash={:#018x}",
        world.body_count() - 1,
        world.joint_count(),
        profile.substeps,
        world.touching_contact_count(),
        world.awake_body_count(),
        world.state_hash(),
    );
}

#[test]
#[ignore = "A3 performance benchmark; run with --release -- --ignored --nocapture --test-threads 1"]
fn bench_30_ragdoll_pile_a3() {
    measure_pile("JOINT_HEAVY 6sub/90Hz", JointProfile::JOINT_HEAVY);
    measure_pile("RAGDOLL_PROFILE 8sub/120Hz", RagdollSettings::RAGDOLL_PROFILE);
}

#[test]
fn thirty_ragdolls_form_a_resting_pile_after_five_seconds() {
    let (mut world, ragdolls) = build_pile_scene(Mode::Strict, RagdollSettings::RAGDOLL_PROFILE);
    for _ in 0..300 {
        world.step_with_math(DT, &PinnedLibm);
        world.validate().expect("pile invariants");
    }
    let mut inter_ragdoll_pairs = 0;
    let mut touching_another = [false; RAGDOLL_COUNT];
    for (i, a) in ragdolls.iter().enumerate() {
        assert!(!a.is_active(&world), "ragdoll {i} must sleep after five seconds");
        for (j, b) in ragdolls.iter().enumerate().skip(i + 1) {
            let touching = a.body_ids().iter().any(|&a_id| {
                b.body_ids().iter().any(|&b_id| {
                    world
                        .contacts_between(a_id, b_id)
                        .iter()
                        .any(|(_, _, manifolds)| {
                            manifolds.iter().any(|m| {
                                m.points()
                                    .iter()
                                    .any(|p| p.separation <= regia_phys_core::constants::LINEAR_SLOP)
                            })
                        })
                })
            });
            if touching {
                inter_ragdoll_pairs += 1;
                touching_another[i] = true;
                touching_another[j] = true;
            }
        }
    }
    println!(
        "resting pile: {inter_ragdoll_pairs} inter-ragdoll pairs; touching another: {touching_another:?}"
    );
    assert!(
        touching_another.into_iter().all(|touching| touching),
        "all thirty ragdolls must contact another ragdoll"
    );
    assert!(
        inter_ragdoll_pairs > 0,
        "the fixture must pile up, not just drop thirty isolated figures"
    );
    let shapes = RagdollSettings::humanoid(Vec3::ZERO, RagdollSettings::RAGDOLL_PROFILE).parts;
    for ragdoll in &ragdolls {
        for (part, &id) in ragdoll.body_ids().iter().enumerate() {
            let bounds = shapes[part].body.shape.geometry.compute_aabb(world.transform(id));
            assert!(bounds.lower.is_finite() && bounds.upper.is_finite());
            assert!(bounds.lower.y >= -regia_phys_core::constants::LINEAR_SLOP);
        }
    }
    let resting = ragdolls.iter().map(|r| r.world_poses(&world)).collect::<Vec<_>>();
    for _ in 0..60 {
        world.step_with_math(DT, &PinnedLibm);
    }
    for (ragdoll, poses) in ragdolls.iter().zip(resting) {
        assert_eq!(
            ragdoll.world_poses(&world),
            poses,
            "a sleeping pile must hold every transform"
        );
    }
}
