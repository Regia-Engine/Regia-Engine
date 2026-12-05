// SPDX-License-Identifier: MPL-2.0
//! Review probes for the lockstep contact pass (ADR-8563).
//!
//! These check properties the acceptance tests leave open: a warmed broadphase matches a fresh one
//! and the reference loop, a restored slice matches an uninterrupted run, a pressed equal-mass
//! stack repeats bit for bit, and extreme but finite masses stay finite. The floating-point
//! environment is the IEEE default ([`regia_detsim::fpu::ensure_default_fp_env`]).

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, DetBroadphase, FloorRule};
use regia_detsim::contact::{ContactBody, ContactConfig, ContactPile, Ram, resolve_all, resolve_all_n2};
use regia_detsim::fpu::{self, ensure_default_fp_env};
use regia_detsim::golden::scenarios::SplitMix64;
use regia_detsim::golden::{self, DetRun, TickRate};

/// Sim step used by the stack soaks (60 Hz).
const DT: f32 = 1.0 / 60.0;
/// Inward acceleration of the pressed stacks (m/s²), the pile's pull.
const PULL: f32 = 4.0;

/// IEEE default, and fail if this thread cannot hold it. The probes below are about that mode.
fn guard() {
    let _before = ensure_default_fp_env();
    let now = fpu::read_fp_env();
    assert!(
        now.was_default(),
        "fp env not IEEE default after the guard: {now:?}"
    );
}

fn disc(x: f32, z: f32, radius: f32) -> BroadBody {
    BroadBody::new([x, 0.0, z], radius, [-1.0, 1.0])
}

fn rest_cfg() -> ContactConfig {
    ContactConfig {
        ram_threshold_m_s: f32::INFINITY,
        bounce_min_speed_m_s: 0.5,
    }
}

#[derive(Clone)]
struct World {
    bodies: Vec<BroadBody>,
    props: Vec<ContactBody>,
    vel: Vec<[f32; 3]>,
}

/// Position and velocity bits. `f32` equality treats -0 as 0, so the compare uses `to_bits`.
fn state_bits(w: &World) -> Vec<[u32; 6]> {
    w.bodies
        .iter()
        .zip(&w.vel)
        .map(|(b, v)| {
            [
                b.pos[0].to_bits(),
                b.pos[1].to_bits(),
                b.pos[2].to_bits(),
                v[0].to_bits(),
                v[1].to_bits(),
                v[2].to_bits(),
            ]
        })
        .collect()
}

fn ram_bits(rams: &[Ram]) -> Vec<(usize, usize, u32, u32)> {
    rams.iter()
        .map(|r| (r.a, r.b, r.closing_speed_m_s.to_bits(), r.impulse.to_bits()))
        .collect()
}

fn resolve_grid(grid: &mut DetBroadphase, w: &mut World, cfg: &ContactConfig) -> Vec<Ram> {
    let mut rams = Vec::new();
    resolve_all(grid, &mut w.bodies, &w.props, &mut w.vel, cfg, &mut rams)
        .expect("review worlds stay in range");
    rams
}

fn resolve_n2(w: &mut World, cfg: &ContactConfig) -> Vec<Ram> {
    let mut rams = Vec::new();
    resolve_all_n2(
        &mut w.bodies,
        &w.props,
        &mut w.vel,
        cfg,
        FloorRule::Bands,
        &mut rams,
    )
    .expect("review worlds stay in range");
    rams
}

/// Seeded overlapping discs, so one pass files many bodies into the same cells.
fn crowd(n: usize, seed: u64) -> World {
    let mut rng = SplitMix64::new(seed);
    let mut w = World {
        bodies: Vec::with_capacity(n),
        props: Vec::with_capacity(n),
        vel: Vec::with_capacity(n),
    };
    for i in 0..n {
        let x = rng.signed() * 2.5;
        let z = rng.signed() * 2.5;
        w.bodies.push(disc(x, z, 0.55));
        w.props.push(ContactBody {
            restitution: 0.2,
            friction: 0.3,
            max_push_m: 0.25,
            ..ContactBody::with_mass(0.4 + i as f32 * 0.15)
        });
        w.vel.push([rng.signed() * 2.0, 0.4, rng.signed() * 2.0]);
    }
    w
}

/// A static wall at x = 0 and `n` discs pressed into it. Centres start 2 cm overlapped.
fn pressed_stack(n: usize, mass_at: impl Fn(usize) -> f32, restitution: f32) -> World {
    let mut w = World {
        bodies: Vec::with_capacity(n + 1),
        props: Vec::with_capacity(n + 1),
        vel: Vec::with_capacity(n + 1),
    };
    w.bodies.push(disc(0.0, 0.0, 1.0));
    w.props.push(ContactBody {
        friction: 0.0,
        ..ContactBody::STATIC
    });
    w.vel.push([0.0; 3]);
    for i in 0..n {
        let x = 1.48 + i as f32 * 0.98;
        w.bodies.push(disc(x, 0.0, 0.5));
        w.props.push(ContactBody {
            restitution,
            friction: 0.0,
            max_push_m: 0.25,
            ..ContactBody::with_mass(mass_at(i))
        });
        w.vel.push([0.0; 3]);
    }
    w
}

fn dynamic_xs(w: &World) -> Vec<f32> {
    w.bodies
        .iter()
        .zip(&w.props)
        .filter(|(_, p)| p.is_dynamic())
        .map(|(b, _)| b.pos[0])
        .collect()
}

/// Pull every dynamic body toward -X, then resolve.
fn pull_step(w: &mut World, grid: &mut DetBroadphase, cfg: &ContactConfig) {
    for ((body, vel), prop) in w.bodies.iter_mut().zip(w.vel.iter_mut()).zip(&w.props) {
        if !prop.is_dynamic() {
            continue;
        }
        vel[0] -= PULL * DT;
        body.pos[0] += vel[0] * DT;
    }
    let _rams = resolve_grid(grid, w, cfg);
}

/// One dynamic disc closing on a static disc at `mass` kg.
///
/// Returns the dynamic velocity and the ram impulse (`None` when the threshold reports none).
fn slam(mass: f32, ram_threshold_m_s: f32) -> ([f32; 3], Option<f32>) {
    guard();
    let mut w = World {
        bodies: vec![disc(0.0, 0.0, 1.0), disc(1.5, 0.0, 1.0)],
        props: vec![
            ContactBody {
                friction: 0.0,
                ..ContactBody::STATIC
            },
            ContactBody {
                friction: 0.0,
                restitution: 0.0,
                max_push_m: f32::INFINITY,
                ..ContactBody::with_mass(mass)
            },
        ],
        vel: vec![[0.0; 3], [-10.0, 0.0, 0.0]],
    };
    let mut grid = DetBroadphase::new(BroadphaseConfig::default());
    let cfg = ContactConfig {
        ram_threshold_m_s,
        bounce_min_speed_m_s: 0.0,
    };
    let rams = resolve_grid(&mut grid, &mut w, &cfg);
    let impulse = rams.first().map(|ram| ram.impulse);
    (w.vel[1], impulse)
}

#[test]
fn a_warmed_grid_matches_a_fresh_grid_and_the_reference_loop() {
    guard();
    let cfg = ContactConfig {
        ram_threshold_m_s: 1.0,
        bounce_min_speed_m_s: 0.0,
    };
    let start = crowd(48, 0xC0FFEE);
    let mut fresh_w = start.clone();
    let mut warm_w = start.clone();
    let mut n2_w = start.clone();

    let mut fresh = DetBroadphase::new(BroadphaseConfig::default());
    let mut warm = DetBroadphase::new(BroadphaseConfig::default());
    // A previous pass files other cells and swap-removes through them. The next pass must not
    // inherit that cell-list order: `gather` sorts slot indices, and `build` clears the cells it
    // reads.
    let mut other = crowd(48, 0xBEEF);
    for body in &mut other.bodies {
        body.pos[0] += 30.0;
        body.pos[2] -= 22.0;
    }
    let _other = resolve_grid(&mut warm, &mut other, &cfg);

    let fresh_rams = resolve_grid(&mut fresh, &mut fresh_w, &cfg);
    let warm_rams = resolve_grid(&mut warm, &mut warm_w, &cfg);
    let n2_rams = resolve_n2(&mut n2_w, &cfg);
    assert!(fresh.stats().contacts > 1, "the crowd produced no contacts");
    assert_eq!(state_bits(&fresh_w), state_bits(&warm_w));
    assert_eq!(state_bits(&fresh_w), state_bits(&n2_w));
    assert_eq!(ram_bits(&fresh_rams), ram_bits(&warm_rams));
    assert_eq!(ram_bits(&fresh_rams), ram_bits(&n2_rams));
}

#[test]
fn restore_then_step_matches_an_uninterrupted_stack() {
    guard();
    let cfg = rest_cfg();
    let mut live = pressed_stack(6, |_| 1.0, 0.0);
    let mut replay = live.clone();
    let mut grid = DetBroadphase::new(BroadphaseConfig::default());
    let mut junk = crowd(16, 0x1111);
    let _junk = resolve_grid(&mut grid, &mut junk, &cfg);

    for _tick in 0..120 {
        pull_step(&mut live, &mut grid, &cfg);
    }
    let saved_bodies = live.bodies.clone();
    let saved_vel = live.vel.clone();
    for _tick in 0..120 {
        pull_step(&mut live, &mut grid, &cfg);
    }

    // A fresh grid, dirtied by a different pass, then the saved slices.
    let mut restored_grid = DetBroadphase::new(BroadphaseConfig::default());
    let mut junk_b = crowd(10, 0x2222);
    for body in &mut junk_b.bodies {
        body.pos[2] += 50.0;
    }
    let _junk_b = resolve_grid(&mut restored_grid, &mut junk_b, &cfg);
    replay.bodies = saved_bodies;
    replay.vel = saved_vel;
    for _tick in 0..120 {
        pull_step(&mut replay, &mut restored_grid, &cfg);
    }
    assert_eq!(
        state_bits(&live),
        state_bits(&replay),
        "restore-then-step diverged from the uninterrupted stack"
    );
}

#[test]
fn equal_mass_stack_is_repeatable_and_reaches_a_fixed_point() {
    guard();
    let cfg = rest_cfg();
    let mut a = pressed_stack(6, |_| 1.0, 0.0);
    let mut b = pressed_stack(6, |_| 1.0, 0.0);
    let mut ga = DetBroadphase::new(BroadphaseConfig::default());
    let mut gb = DetBroadphase::new(BroadphaseConfig::default());
    let mut at_2k = None;
    for tick in 0..8_000 {
        pull_step(&mut a, &mut ga, &cfg);
        pull_step(&mut b, &mut gb, &cfg);
        let bits_a = state_bits(&a);
        assert_eq!(
            bits_a,
            state_bits(&b),
            "two equal-mass soaks diverged at tick {tick}"
        );
        if tick == 1_999 {
            at_2k = Some(bits_a);
        }
    }
    let early = at_2k.expect("tick 2000 was recorded");
    assert_eq!(
        early,
        state_bits(&a),
        "equal-mass stack still moved between tick 2000 and tick 8000: xs {:?}",
        dynamic_xs(&a)
    );
}

#[test]
fn two_contact_piles_match_past_the_golden_length() {
    guard();
    let mut a = ContactPile::with_bodies("contact_pile", ContactPile::BODIES);
    let mut b = ContactPile::with_bodies("contact_pile", ContactPile::BODIES);
    let run = DetRun::new(0x5eed_0c0e, 2_000, TickRate::DEFAULT);
    let diverged = golden::compare(&mut a, &mut b, &run, None).expect("pile compare");
    assert!(diverged.is_none(), "two contact_pile runs diverged: {diverged:?}");
}

#[test]
fn finite_masses_through_1e37_stop_against_a_static_partner() {
    // Closing speed 10 m/s, restitution 0, static partner so w = inv_mass.
    // j = closing / inv_mass stays finite through 1e37 kg, and the velocity write is
    // `n * j * inv_mass` in that order. The bits below are that product, not the
    // overflow-safe form (ADR-8651).
    for mass in [1.0_f32, 1.0e6, 1.0e8, 1.0e20, 1.0e30, 1.0e37] {
        let inv = ContactBody::with_mass(mass).inv_mass;
        let j = 10.0 / inv;
        assert!(j.is_finite(), "mass {mass:e} overflowed j (inv_mass {inv:e})");
        let (vel, impulse) = slam(mass, 0.0);
        let expected_x = -10.0 + j * inv;
        assert_eq!(
            vel[0].to_bits(),
            expected_x.to_bits(),
            "mass {mass:e} left the old velocity product: vel {vel:?}, expected {expected_x}"
        );
        assert!(
            vel[0].abs() < 1.0e-2,
            "mass {mass:e} did not stop: vel {vel:?}, inv_mass {inv:e}"
        );
        assert_eq!(vel[1].to_bits(), 0.0_f32.to_bits());
        assert_eq!(vel[2].to_bits(), 0.0_f32.to_bits());
        let impulse = impulse.expect("closing 10 m/s is a ram");
        assert_eq!(impulse.to_bits(), j.to_bits(), "mass {mass:e} impulse changed");
    }
}

/// `with_mass(1e38)` against a static partner once stored `[NaN, 0.0, NaN]`. Finite inputs must
/// stay finite (ADR-8651).
#[test]
fn with_mass_1e38_against_a_static_partner_stays_finite() {
    let mass = 1.0e38_f32;
    let body = ContactBody {
        friction: 0.0,
        restitution: 0.0,
        max_push_m: f32::INFINITY,
        ..ContactBody::with_mass(mass)
    };
    assert!(body.validate(1).is_ok(), "validate must still accept {mass:e}");
    assert!(body.inv_mass.is_finite() && body.inv_mass > 0.0);

    let (vel, impulse) = slam(mass, 0.0);
    assert!(
        vel[0].is_finite() && vel[1].is_finite() && vel[2].is_finite(),
        "stored vel {vel:?} (inv_mass {:e})",
        body.inv_mass
    );
    // Static partner, restitution 0: the safe product is the closing speed, so the body stops.
    assert_eq!(vel[0].to_bits(), 0.0_f32.to_bits(), "did not stop: {vel:?}");
    assert_eq!(vel[1].to_bits(), 0.0_f32.to_bits());
    assert_eq!(vel[2].to_bits(), 0.0_f32.to_bits());
    let impulse = impulse.expect("closing 10 m/s is a ram");
    assert!(impulse.is_finite(), "ram impulse {impulse}");
    assert_eq!(impulse.to_bits(), f32::MAX.to_bits());
}

/// A tangent component must not become NaN when friction is 0 and `j` overflows.
#[test]
fn huge_mass_with_a_tangent_velocity_stays_finite() {
    guard();
    let mut w = World {
        bodies: vec![disc(0.0, 0.0, 1.0), disc(1.5, 0.0, 1.0)],
        props: vec![
            ContactBody {
                friction: 0.0,
                ..ContactBody::STATIC
            },
            ContactBody {
                friction: 0.0,
                restitution: 0.0,
                max_push_m: f32::INFINITY,
                ..ContactBody::with_mass(1.0e38)
            },
        ],
        vel: vec![[0.0; 3], [-10.0, 0.0, 4.0]],
    };
    let mut grid = DetBroadphase::new(BroadphaseConfig::default());
    let cfg = ContactConfig {
        ram_threshold_m_s: f32::INFINITY,
        bounce_min_speed_m_s: 0.0,
    };
    let _rams = resolve_grid(&mut grid, &mut w, &cfg);
    assert_eq!(w.vel[0], [0.0; 3], "static partner was written");
    assert!(
        w.vel[1].iter().all(|c| c.is_finite()),
        "tangent case stored {:?}",
        w.vel[1]
    );
    assert_eq!(w.vel[1][0].to_bits(), 0.0_f32.to_bits(), "{:?}", w.vel[1]);
    assert_eq!(w.vel[1][1].to_bits(), 0.0_f32.to_bits());
    // Friction is 0, so the tangent component is left as it was.
    assert_eq!(w.vel[1][2].to_bits(), 4.0_f32.to_bits(), "{:?}", w.vel[1]);
}

/// Two dynamic huge masses: `j` overflows and each body takes half the closing speed.
#[test]
fn two_huge_masses_stop_each_other_with_finite_velocities() {
    guard();
    let heavy = ContactBody {
        friction: 0.4,
        restitution: 0.0,
        max_push_m: f32::INFINITY,
        ..ContactBody::with_mass(1.0e38)
    };
    assert!(heavy.validate(0).is_ok());
    let mut w = World {
        bodies: vec![disc(0.0, 0.0, 1.0), disc(1.5, 0.0, 1.0)],
        props: vec![heavy, heavy],
        vel: vec![[10.0, 1.0, 3.0], [-10.0, -2.0, -5.0]],
    };
    let mut grid = DetBroadphase::new(BroadphaseConfig::default());
    let cfg = ContactConfig {
        ram_threshold_m_s: 0.0,
        bounce_min_speed_m_s: 0.0,
    };
    let rams = resolve_grid(&mut grid, &mut w, &cfg);
    for (slot, vel) in w.vel.iter().enumerate() {
        assert!(
            vel.iter().all(|c| c.is_finite()) && w.bodies[slot].pos.iter().all(|c| c.is_finite()),
            "slot {slot} vel {vel:?} pos {:?}",
            w.bodies[slot].pos
        );
    }
    // Closing speed 20 m/s along +X, equal inverse mass, restitution 0: each loses 10 m/s of it.
    assert_eq!(w.vel[0][0].to_bits(), 0.0_f32.to_bits(), "{:?}", w.vel[0]);
    assert_eq!(w.vel[1][0].to_bits(), 0.0_f32.to_bits(), "{:?}", w.vel[1]);
    // Vertical velocity is never written.
    assert_eq!(w.vel[0][1].to_bits(), 1.0_f32.to_bits());
    assert_eq!(w.vel[1][1].to_bits(), (-2.0_f32).to_bits());
    // `j` overflowed, so the tangential impulse is not finite and is not written.
    assert_eq!(w.vel[0][2].to_bits(), 3.0_f32.to_bits(), "{:?}", w.vel[0]);
    assert_eq!(w.vel[1][2].to_bits(), (-5.0_f32).to_bits(), "{:?}", w.vel[1]);
    let ram = rams.first().expect("one ram");
    assert!(ram.impulse.is_finite() && ram.closing_speed_m_s.is_finite());
    assert_eq!(ram.impulse.to_bits(), f32::MAX.to_bits());
}
