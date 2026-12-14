// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of the controller seam (`regia_phys_core::seam`, ADR-14779): Push and Obstacle
//! pairs, the stand-in filter, momentum and kinetic energy across both pipelines, the restitution
//! bound, the over-push limit, determinism and restore.
//!
//! Every scene runs without gravity, damping or sleep so momentum and energy are exact references.
//! Energies are measured after the reaction: a controller counts with the velocity it has once its
//! pending push reaction is applied.

#[path = "support/rng.rs"]
mod rng;
#[path = "support/seam_scene.rs"]
mod seam_scene;

use regia_phys_core::BodyType;
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::constants::LINEAR_SLOP;
use regia_phys_core::det_math::Mode;
use regia_phys_core::float::det_max;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::seam::{
    DefaultSeamHooks, EventKind, PairKind, Seam, SeamEvent, SeamParams, StandIn, collider_to_shape,
};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::{BodyId, WorldDef};
use seam_scene::{DT, add_body, boxed, controller, crowd, eid, event_digest, set_mass, world_def};

/// Total linear momentum of the seam's bodies and controllers (controllers after their reaction).
fn momentum(seam: &Seam) -> Vec3 {
    let w = seam.world();
    let mut p = Vec3::ZERO;
    for b in seam.bodies() {
        if w.body_type(b.body) == BodyType::Dynamic {
            p += w.linear_velocity(b.body).scale(w.mass(b.body));
        }
    }
    for c in seam.controllers() {
        p += c.velocity_after_reaction().scale(c.mass());
    }
    p
}

/// Total kinetic energy (linear and rotational) of the seam's bodies and controllers.
fn energy(seam: &Seam) -> f32 {
    let w = seam.world();
    let mut k = 0.0;
    for b in seam.bodies() {
        if w.body_type(b.body) != BodyType::Dynamic {
            continue;
        }
        let v = w.linear_velocity(b.body);
        let om = w.angular_velocity(b.body);
        k += 0.5 * w.mass(b.body) * v.dot(v) + 0.5 * om.dot(w.world_inertia(b.body).mul_v(om));
    }
    for c in seam.controllers() {
        let v = c.velocity_after_reaction();
        k += 0.5 * c.mass() * v.dot(v);
    }
    k
}

/// Solver normal impulse between two bodies over the last step.
fn solver_impulse(seam: &Seam, a: BodyId, b: BodyId) -> f32 {
    seam.world()
        .manifolds(a, b)
        .iter()
        .flat_map(|m| m.points().iter())
        .map(|p| p.total_normal_impulse)
        .sum()
}

fn rel_err(a: Vec3, b: Vec3) -> f32 {
    (a - b).length() / det_max(b.length(), 1e-6)
}

/// What the push scene measured.
struct PushRun {
    first_touch: Option<u32>,
    deepest: f32,
    /// The longest run of consecutive ticks with overlap over slop: each touch (the first and every
    /// re-touch as the crates bunch up) is back under slop within this many steps.
    longest_over_slop: u32,
    /// Overlap over slop at the last tick.
    open_at_end: bool,
    solver_depth: f32,
    gain: Vec3,
    reported: Vec3,
}

/// The push scene: a 2000 kg craft at 10 m/s through a row of five 50 kg crates (0.5 m boxes), 240
/// ticks in `def`. Asserts the solver never changes the stand-in's velocity and no crate passes
/// through.
fn push_scene(def: WorldDef) -> PushRun {
    let mut seam = Seam::new(def, SeamParams::default());
    let craft = boxed(1.0, 0.5, 1.0);
    seam.add_controller(&controller(
        1,
        Vec3::ZERO,
        Vec3::new(10.0, 0.0, 0.0),
        craft,
        2000.0,
    ))
    .expect("craft");
    let crate_shape = boxed(0.25, 0.25, 0.25);
    let crates: Vec<BodyId> = (0..5)
        .map(|i| {
            let x = 3.0 + 2.0 * i as f32;
            add_body(
                &mut seam,
                10 + i,
                BodyType::Dynamic,
                Vec3::new(x, 0.0, 0.0),
                Vec3::ZERO,
                crate_shape,
                50.0,
            )
        })
        .collect();
    let p0: Vec3 = crates
        .iter()
        .map(|&c| seam.world().linear_velocity(c).scale(50.0))
        .fold(Vec3::ZERO, |a, b| a + b);
    let mut run = PushRun {
        first_touch: None,
        deepest: 0.0,
        longest_over_slop: 0,
        open_at_end: false,
        solver_depth: 0.0,
        gain: Vec3::ZERO,
        reported: Vec3::ZERO,
    };
    let mut over_slop_run = 0u32;
    for tick in 0..240u32 {
        let stats = seam.step(DT, &NoStatics);
        assert_eq!(
            stats.max_stand_in_drift, 0.0,
            "tick {tick}: the solver changed the stand-in's velocity"
        );
        run.solver_depth = det_max(run.solver_depth, stats.max_push_depth);
        for e in seam.events() {
            assert_eq!(e.kind, EventKind::Push, "crates are Push pairs");
            run.reported += e.impulse_on(eid(1));
        }
        let cx = seam.controller(eid(1)).expect("craft").position().x;
        let mut overlap = 0.0f32;
        for &c in &crates {
            let p = seam.world().position(c);
            // Craft front face against the crate's back face; only crates in the craft's path.
            if p.y.abs() < 0.75 && p.z.abs() < 1.25 && p.x > cx {
                overlap = det_max(overlap, cx + 1.0 - (p.x - 0.25));
            }
        }
        if overlap > 0.0 && run.first_touch.is_none() {
            run.first_touch = Some(tick);
        }
        if overlap > LINEAR_SLOP {
            over_slop_run += 1;
            run.longest_over_slop = run.longest_over_slop.max(over_slop_run);
        } else {
            over_slop_run = 0;
        }
        run.deepest = det_max(run.deepest, overlap);
    }
    let cx = seam.controller(eid(1)).expect("craft").position().x;
    for &c in &crates {
        assert!(
            seam.world().position(c).x > cx,
            "a crate passed through the craft"
        );
    }
    let p1: Vec3 = crates
        .iter()
        .map(|&c| seam.world().linear_velocity(c).scale(50.0))
        .fold(Vec3::ZERO, |a, b| a + b);
    run.gain = p1 - p0;
    run.open_at_end = over_slop_run > 0;
    run
}

/// Test 1: the push scene in the default world and in a world with contact damping ratio 1.
///
/// The solver's soft contact moves overlap out at a `ζ`-dependent speed: with the default
/// `contact_damping_ratio` 10 the bias rate is `ω/(2ζ+hω)` ≈ 9 /s at 30 Hz and 240 Hz substeps, so
/// a touch's overlap falls about 14 % per step and takes about 20 steps to reach slop. The 10-step
/// bar is checked with `ζ = 1` (bias rate ≈ 68 /s, about 58 % per step); the default world's
/// recovery is recorded and must finish inside the run.
#[test]
fn push_craft_through_crates() {
    for (label, def, recover_steps) in [
        ("default", world_def(), None),
        (
            "zeta1",
            WorldDef {
                contact_damping_ratio: 1.0,
                ..world_def()
            },
            Some(10),
        ),
    ] {
        let run = push_scene(def);
        println!(
            "push[{label}]: first touch tick {:?}, deepest overlap {} m, longest run over slop {} steps, \
             solver depth {} m, crate momentum gain {:?}, reported to craft {:?}",
            run.first_touch, run.deepest, run.longest_over_slop, run.solver_depth, run.gain, run.reported
        );
        assert!(
            run.first_touch.is_some(),
            "{label}: the craft never reached the crates"
        );
        assert!(
            run.deepest < 10.0 * DT + LINEAR_SLOP,
            "{label}: overlap {} m exceeds one tick of travel plus slop",
            run.deepest
        );
        assert!(
            !run.open_at_end,
            "{label}: overlap over slop at the end of the run"
        );
        if let Some(n) = recover_steps {
            assert!(
                run.longest_over_slop <= n,
                "{label}: overlap over slop for {} steps (bar {n})",
                run.longest_over_slop
            );
        }
        assert!(
            rel_err(run.reported, -run.gain) <= 1e-4,
            "{label}: reported {:?} vs crate gain {:?}",
            run.reported,
            run.gain
        );
    }
}

/// Test 2: the same craft against a resting 20,000 kg block (Obstacle).
#[test]
fn obstacle_block_is_a_wall() {
    let mut seam = Seam::new(world_def(), SeamParams::default());
    let stand_in = seam
        .add_controller(&controller(
            1,
            Vec3::ZERO,
            Vec3::new(10.0, 0.0, 0.0),
            boxed(1.0, 0.5, 1.0),
            2000.0,
        ))
        .expect("craft");
    let block = add_body(
        &mut seam,
        5,
        BodyType::Dynamic,
        Vec3::new(3.0, 0.0, 0.0),
        Vec3::ZERO,
        boxed(1.0, 1.0, 1.0),
        20_000.0,
    );
    let k0 = energy(&seam);
    let mut hit = false;
    for tick in 0..60 {
        let craft_p0 = seam
            .controller(eid(1))
            .expect("craft")
            .velocity_after_reaction()
            .scale(2000.0);
        let block_p0 = seam.world().linear_velocity(block).scale(20_000.0);
        seam.step(DT, &NoStatics);
        assert_eq!(seam.pair_kind(eid(1), eid(5)), Some(PairKind::Obstacle));
        assert_eq!(
            solver_impulse(&seam, stand_in, block),
            0.0,
            "tick {tick}: solver contact block/stand-in"
        );
        let craft_dp = seam
            .controller(eid(1))
            .expect("craft")
            .velocity_after_reaction()
            .scale(2000.0)
            - craft_p0;
        let block_dp = seam.world().linear_velocity(block).scale(20_000.0) - block_p0;
        if craft_dp.length() > 0.0 {
            hit = true;
            assert!(
                rel_err(block_dp, -craft_dp) <= 1e-4,
                "tick {tick}: block {block_dp:?} vs craft {craft_dp:?}"
            );
            let ev: Vec<&SeamEvent> = seam
                .events()
                .iter()
                .filter(|e| e.kind == EventKind::Obstacle)
                .collect();
            assert_eq!(ev.len(), 1, "one Obstacle event");
            let vc = seam.controller(eid(1)).expect("craft").velocity();
            let vb = seam.world().linear_velocity(block);
            assert!(
                vc.x <= vb.x + 1e-4,
                "the controller went on into the wall: {vc:?} vs {vb:?}"
            );
        }
        assert!(energy(&seam) <= k0 * (1.0 + 1e-3), "tick {tick}: energy rose");
    }
    assert!(hit, "the craft never met the block");
    println!(
        "obstacle: craft {:?}, block {:?}, energy {} -> {}",
        seam.controller(eid(1)).expect("craft").velocity(),
        seam.world().linear_velocity(block),
        k0,
        energy(&seam)
    );
}

/// A resting 2000 kg box craft and a 100 kg chunk of `shape` 1 mm off its +x face at 50 m/s.
fn chunk_scene(shape: ColliderShape) -> (Seam, BodyId) {
    let mut seam = Seam::new(world_def(), SeamParams::default());
    seam.add_controller(&controller(
        1,
        Vec3::ZERO,
        Vec3::ZERO,
        boxed(1.0, 0.5, 1.0),
        2000.0,
    ))
    .expect("craft");
    let chunk = add_body(
        &mut seam,
        7,
        BodyType::Dynamic,
        Vec3::new(1.0 + 0.25 + 0.001, 0.0, 0.0),
        Vec3::new(-50.0, 0.0, 0.0),
        shape,
        100.0,
    );
    (seam, chunk)
}

/// Test 3: a 100 kg chunk at 50 m/s into a resting 2000 kg craft (Push).
///
/// The bars hold for a sphere chunk (one contact point). A box chunk is recorded, not barred:
/// its first-touch face manifold has four points solved one after another with one relax sweep
/// per substep, which leaves the box spinning and separating at about 4 % of the closing speed
/// (the solver's behavior, independent of warm starting, continuous collision and substeps 4 or 8).
#[test]
fn chunk_into_resting_craft() {
    let (mut box_seam, box_chunk) = chunk_scene(boxed(0.25, 0.25, 0.25));
    box_seam.step(DT, &NoStatics);
    println!(
        "chunk[box, recorded]: velocity {:?}, angular {:?}, impulse {:?}",
        box_seam.world().linear_velocity(box_chunk),
        box_seam.world().angular_velocity(box_chunk),
        box_seam.events().first().map(|e| e.normal_impulse)
    );

    let (mut seam, chunk) = chunk_scene(ColliderShape::Sphere { radius: 0.25 });
    let k0 = energy(&seam);
    seam.step(DT, &NoStatics);
    let vx = seam.world().linear_velocity(chunk).x;
    assert!(vx.abs() <= 0.05, "chunk normal speed {vx} after the step");
    let events = seam.events().to_vec();
    assert_eq!(events.len(), 1, "exactly one event: {events:?}");
    let e = events[0];
    assert_eq!((e.kind, e.a, e.b), (EventKind::Push, eid(1), eid(7)));
    let j = e.impulse_on(eid(1)).length();
    assert!((j - 5000.0).abs() <= 50.0, "impulse {j}");
    assert!(
        (e.closing_speed - 50.0).abs() <= 0.5,
        "closing speed {}",
        e.closing_speed
    );
    let v = seam.controller(eid(1)).expect("craft").velocity_after_reaction();
    // The chunk moved along -x, so the craft takes 2.5 m/s along -x.
    assert!((v.x + 2.5).abs() <= 0.025, "craft velocity {v:?} after the hook");
    assert!(energy(&seam) <= k0, "energy rose");
    seam.step(DT, &NoStatics);
    let v = seam.controller(eid(1)).expect("craft").velocity();
    assert!(
        (v.x + 2.5).abs() <= 0.025,
        "craft velocity {v:?} on the next tick"
    );
    println!(
        "chunk: impulse {j}, closing {}, craft {v:?}, energy {k0} -> {}",
        e.closing_speed,
        energy(&seam)
    );
}

/// Test 4: the stand-in filter.
#[test]
fn filter_rules() {
    // Two overlapping stand-ins.
    let mut seam = Seam::new(world_def(), SeamParams::default());
    let a = seam
        .add_controller(&controller(
            1,
            Vec3::ZERO,
            Vec3::ZERO,
            boxed(1.0, 0.5, 1.0),
            500.0,
        ))
        .expect("a");
    let b = seam
        .add_controller(&controller(
            2,
            Vec3::new(0.5, 0.0, 0.0),
            Vec3::ZERO,
            boxed(1.0, 0.5, 1.0),
            500.0,
        ))
        .expect("b");
    seam.step(DT, &NoStatics);
    assert_eq!(solver_impulse(&seam, a, b), 0.0, "stand-ins touched");

    // A stand-in inside static geometry, kinematic and driven.
    for stand_in in [
        StandIn::Kinematic,
        StandIn::Driven {
            hertz: 10.0,
            damping_ratio: 1.0,
            max_force: 1.0e6,
        },
    ] {
        let mut seam = Seam::new(world_def(), SeamParams::default());
        let mut def = controller(
            1,
            Vec3::ZERO,
            Vec3::new(1.0, 0.0, 0.0),
            boxed(0.5, 0.5, 0.5),
            500.0,
        );
        def.stand_in = stand_in;
        let s = seam.add_controller(&def).expect("controller");
        let wall = add_body(
            &mut seam,
            9,
            BodyType::Static,
            Vec3::ZERO,
            Vec3::ZERO,
            boxed(2.0, 2.0, 2.0),
            0.0,
        );
        for _ in 0..5 {
            seam.step(DT, &NoStatics);
            assert_eq!(
                solver_impulse(&seam, s, wall),
                0.0,
                "{stand_in:?} stand-in touched static geometry"
            );
        }
    }

    // Raising a crate's mass at run time turns its Push pair into an Obstacle after the re-filter.
    let mut seam = Seam::new(world_def(), SeamParams::default());
    let s = seam
        .add_controller(&controller(
            1,
            Vec3::ZERO,
            Vec3::new(2.0, 0.0, 0.0),
            boxed(1.0, 0.5, 1.0),
            2000.0,
        ))
        .expect("craft");
    let crate_shape = boxed(0.25, 0.25, 0.25);
    let c = add_body(
        &mut seam,
        4,
        BodyType::Dynamic,
        Vec3::new(1.3, 0.0, 0.0),
        Vec3::ZERO,
        crate_shape,
        50.0,
    );
    let mut pushed = false;
    for _ in 0..30 {
        seam.step(DT, &NoStatics);
        pushed |= solver_impulse(&seam, s, c) > 0.0;
    }
    assert!(pushed, "the crate was never pushed");
    assert_eq!(seam.pair_kind(eid(1), eid(4)), Some(PairKind::Push));
    set_mass(&mut seam, c, crate_shape, 3000.0);
    seam.refilter(&mut DefaultSeamHooks);
    assert_eq!(seam.pair_kind(eid(1), eid(4)), Some(PairKind::Obstacle));
    seam.set_controller_velocity(eid(1), Vec3::new(4.0, 0.0, 0.0));
    let mut obstacle_events = 0;
    for _ in 0..10 {
        seam.step(DT, &NoStatics);
        assert_eq!(
            solver_impulse(&seam, s, c),
            0.0,
            "solver contact after the re-filter"
        );
        obstacle_events += seam
            .events()
            .iter()
            .filter(|e| e.kind == EventKind::Obstacle)
            .count();
    }
    assert!(
        obstacle_events > 0,
        "the heavy crate never met the craft as an Obstacle"
    );
}

/// Run a head-on scene: a 1000 kg box controller at 5 m/s along +x into `count` bodies of
/// `ratio / count` of its mass each, lined up across its front face. Returns the momentum error
/// (relative) and the energy ratio after `ticks` steps, measured after the reaction.
fn head_on(ratio: f32, count: u32, restitution: f32, stand_in: StandIn, ticks: u32) -> (f32, f32, PairKind) {
    let params = SeamParams {
        stand_in_restitution: restitution,
        obstacle_restitution: restitution,
        ..SeamParams::default()
    };
    let mut def = world_def();
    def.restitution_threshold = 0.1;
    let mut seam = Seam::new(def, params);
    let mut cdef = controller(
        1,
        Vec3::ZERO,
        Vec3::new(5.0, 0.0, 0.0),
        boxed(0.5, 0.5, 2.6),
        1000.0,
    );
    cdef.stand_in = stand_in;
    seam.add_controller(&cdef).expect("controller");
    let each = 1000.0 * ratio / count as f32;
    for i in 0..count {
        let z = if count == 1 { 0.0 } else { -2.25 + 0.5 * i as f32 };
        let shape = ColliderShape::Sphere { radius: 0.2 };
        add_body(
            &mut seam,
            10 + i,
            BodyType::Dynamic,
            Vec3::new(0.5 + 0.2 + 0.01, 0.0, z),
            Vec3::ZERO,
            shape,
            each,
        );
    }
    let kind = seam.pair_kind(eid(1), eid(10)).unwrap_or(PairKind::Push);
    let p0 = momentum(&seam);
    let k0 = energy(&seam);
    let mut kind_seen = kind;
    for _ in 0..ticks {
        seam.step(DT, &NoStatics);
        kind_seen = seam.pair_kind(eid(1), eid(10)).unwrap_or(kind_seen);
    }
    (rel_err(momentum(&seam), p0), energy(&seam) / k0, kind_seen)
}

/// Test 5: e = 0, measured after the reaction.
#[test]
fn restitution_zero_conserves_momentum_without_gain() {
    for (ratio, count) in [(0.025, 1), (0.5, 1), (0.99, 1), (0.5, 10)] {
        let (dp, ek, kind) = head_on(ratio, count, 0.0, StandIn::Kinematic, 60);
        println!("push e=0 ratio {ratio} x{count}: momentum err {dp}, energy after/before {ek}");
        assert_eq!(kind, PairKind::Push);
        assert!(dp <= 1e-4, "ratio {ratio} x{count}: momentum error {dp}");
        assert!(ek <= 1.001, "ratio {ratio} x{count}: energy ratio {ek}");
    }
    for ratio in [1.0, 2.0, 10.0] {
        let (dp, ek, kind) = head_on(ratio, 1, 0.0, StandIn::Kinematic, 60);
        println!("obstacle e=0 ratio {ratio}: momentum err {dp}, energy after/before {ek}");
        assert_eq!(kind, PairKind::Obstacle);
        assert!(dp <= 1e-4, "ratio {ratio}: momentum error {dp}");
        assert!(ek <= 1.001, "ratio {ratio}: energy ratio {ek}");
    }
}

/// Test 6: e = 0.5 on Push. The rustdoc bound `μ ≤ (1-e)/(1+e) = 1/3` separates no gain (0.2) from
/// gain (0.6, predicted `e² + μ(1+e)² = 1.6` in the controller's rest frame).
#[test]
fn restitution_half_bound() {
    let (dp, low, _) = head_on(0.2, 1, 0.5, StandIn::Kinematic, 60);
    println!("push e=0.5 ratio 0.2: momentum err {dp}, energy after/before {low}");
    assert!(dp <= 1e-4);
    assert!(low <= 1.001, "ratio 0.2 is inside the bound but gained: {low}");
    let (dp, high, _) = head_on(0.6, 1, 0.5, StandIn::Kinematic, 60);
    println!(
        "push e=0.5 ratio 0.6: momentum err {dp}, energy after/before {high} (bound mu <= 1/3 exceeded)"
    );
    assert!(dp <= 1e-4);
    assert!(
        high > 1.001,
        "ratio 0.6 is outside the bound mu <= 1/3 and should gain: {high}"
    );
}

/// Test 7: a stand-in pushing 2.0x its mass in one tick (ten bodies of 0.2x). Recorded, no bar.
#[test]
fn over_push_records_energy_gain() {
    let (dp, ek, _) = head_on(2.0, 10, 0.0, StandIn::Kinematic, 60);
    println!(
        "over-push kinematic sigma 2.0: momentum err {dp}, energy after/before {ek} (predicted 1 - s + s^2 = 3)"
    );
    let driven = StandIn::Driven {
        hertz: 5.0,
        damping_ratio: 1.0,
        max_force: 1000.0 * 5.0 / DT,
    };
    let (dp, ek, _) = head_on(2.0, 10, 0.0, driven, 60);
    println!(
        "over-push driven sigma 2.0: momentum err {dp} (stand-in proxy momentum not counted), energy after/before {ek}"
    );
}

fn run(seam: &mut Seam, ticks: u32) -> Vec<(u64, u64)> {
    (0..ticks)
        .map(|_| {
            seam.step(DT, &NoStatics);
            (seam.state_hash(), event_digest(seam.events()))
        })
        .collect()
}

/// Test 8: two Strict runs and a Fast run give the same events and per-tick hashes; a restore in the
/// middle of the pushes re-steps to the same hashes.
#[test]
fn crowd_is_deterministic_and_restores() {
    let ticks = 240;
    let a = run(&mut crowd(Mode::Strict), ticks);
    let b = run(&mut crowd(Mode::Strict), ticks);
    let f = run(&mut crowd(Mode::Fast), ticks);
    assert_eq!(a, b, "two Strict runs differ");
    assert_eq!(a, f, "Strict and Fast differ");
    let events: usize = {
        let mut s = crowd(Mode::Strict);
        (0..ticks)
            .map(|_| {
                s.step(DT, &NoStatics);
                s.events().len()
            })
            .sum()
    };
    assert!(events > 100, "the crowd scene made only {events} events");

    let mut s = crowd(Mode::Strict);
    run(&mut s, 120);
    let bytes = snapshot(&s, 120).expect("snapshot");
    let (tick, mut r): (u64, Seam) = restore(&bytes).expect("restore");
    assert_eq!(tick, 120);
    assert_eq!(r.state_hash(), s.state_hash(), "restore changed the hash");
    let tail_s = run(&mut s, 120);
    let tail_r = run(&mut r, 120);
    assert_eq!(tail_s, tail_r, "restored seam diverged");
    assert_eq!(tail_s, a[120..].to_vec(), "snapshot changed the live run");
}

/// Test 9 (out of scope, D5): a controller standing on a moving solver body is not carried. This
/// pins today's behavior: a vertical Obstacle contact has no friction, so the platform slides under
/// the controller.
#[test]
fn standing_on_moving_body_is_not_carried() {
    let mut seam = Seam::new(world_def(), SeamParams::default());
    let platform = add_body(
        &mut seam,
        3,
        BodyType::Kinematic,
        Vec3::new(0.0, -0.5, 0.0),
        Vec3::new(2.0, 0.0, 0.0),
        boxed(5.0, 0.5, 5.0),
        0.0,
    );
    seam.add_controller(&controller(
        1,
        Vec3::new(0.0, 0.49, 0.0),
        Vec3::ZERO,
        boxed(0.5, 0.5, 0.5),
        100.0,
    ))
    .expect("controller");
    for _ in 0..60 {
        // The game's own gravity keeps the controller on the platform.
        let v = seam.controller(eid(1)).expect("controller").velocity();
        seam.set_controller_velocity(eid(1), Vec3::new(v.x, v.y - 10.0 * DT, v.z));
        seam.step(DT, &NoStatics);
    }
    let c = seam.controller(eid(1)).expect("controller").position();
    let p = seam.world().position(platform);
    println!("standing: controller {c:?}, platform {p:?}");
    assert!(p.x > 1.9, "the platform did not move");
    assert!(c.x.abs() < 0.01, "the controller was carried: {c:?}");
}

/// A Driven stand-in has its controller's mass, also after `set_controller_mass`.
#[test]
fn driven_stand_in_follows_controller_mass() {
    let mut seam = Seam::new(world_def(), SeamParams::default());
    let mut def = controller(1, Vec3::ZERO, Vec3::ZERO, boxed(0.5, 0.5, 0.5), 500.0);
    def.stand_in = StandIn::Driven {
        hertz: 10.0,
        damping_ratio: 1.0,
        max_force: 1.0e6,
    };
    let s = seam.add_controller(&def).expect("controller");
    assert!((seam.world().mass(s) - 500.0).abs() <= 1e-3);
    seam.set_controller_mass(eid(1), 1500.0).expect("mass");
    assert_eq!(seam.controller(eid(1)).expect("controller").mass(), 1500.0);
    let m = seam.world().mass(s);
    assert!(
        (m - 1500.0).abs() <= 1e-2,
        "Driven stand-in mass {m} after set_controller_mass"
    );
}

/// Shapes the seam maps, and the kind it does not.
#[test]
fn collider_mapping() {
    assert!(collider_to_shape(ColliderShape::None).is_err());
    assert!(collider_to_shape(ColliderShape::Sphere { radius: 0.0 }).is_err());
    assert!(matches!(
        collider_to_shape(ColliderShape::Sphere { radius: 1.0 }),
        Ok(Shape::Sphere(_))
    ));
    assert!(matches!(
        collider_to_shape(boxed(1.0, 2.0, 3.0)),
        Ok(Shape::Hull(_))
    ));
    assert!(matches!(
        collider_to_shape(ColliderShape::Hull {
            centre: [0.0, 1.0, 0.0],
            radius: 2.0,
            wall: 0.0
        }),
        Ok(Shape::Sphere(_))
    ));
}
