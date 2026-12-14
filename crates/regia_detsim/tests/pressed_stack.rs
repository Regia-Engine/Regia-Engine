// SPDX-License-Identifier: MPL-2.0
//! The 100:1 pressed-stack limit of the lockstep contact pass (ADR-10584).
//!
//! A static disc of radius 1 m sits at the origin. Four discs of radius 0.5 m start 2 cm
//! overlapped (`x = 1.48 + i * 0.98`). Each dynamic disc is pulled at 4 m/s² toward −X for
//! 1/60 s, then one contact pass runs. `max_push_m` is 0.25 m. Restitution and friction are
//! 0. The bounce floor is 0.5 m/s. Steps are counted from 0: step `n` is the `n + 1`-th pull and
//! contact pass.

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, DetBroadphase};
use regia_detsim::contact::{ContactBody, ContactConfig, resolve_all};
use regia_detsim::fpu::{self, ensure_default_fp_env};

/// Sim step of the stack soaks (60 Hz).
const DT: f32 = 1.0 / 60.0;
/// Inward acceleration (m/s²).
const PULL: f32 = 4.0;
/// Steps over which a stack must keep spawn order to count as holding.
const HOLD_TICKS: u32 = 200;
/// Zero-based step after which the 1, 100, 1, 100 kg order is first crossed.
const CROSS_TICK: u32 = 60;

/// Dynamic-disc centres (x, m) after step `CROSS_TICK` for masses 1, 100, 1, 100 kg.
const CROSSED_AT_TICK_60: &str = "[0.5012444, 1.5042899, 1.2512444, 2.5042899]";

struct World {
    bodies: Vec<BroadBody>,
    props: Vec<ContactBody>,
    vel: Vec<[f32; 3]>,
}

/// IEEE default after the guard. The measurement is about that mode.
fn guard() {
    let _before = ensure_default_fp_env();
    let now = fpu::read_fp_env();
    assert!(
        now.was_default(),
        "fp env not IEEE default after the guard: {now:?}"
    );
}

fn disc(x: f32, radius: f32) -> BroadBody {
    BroadBody::new([x, 0.0, 0.0], radius, [-1.0, 1.0])
}

fn rest_cfg() -> ContactConfig {
    ContactConfig {
        ram_threshold_m_s: f32::INFINITY,
        bounce_min_speed_m_s: 0.5,
    }
}

/// A static wall at x = 0 and four discs pressed into it.
///
/// `even_heavy` puts 100 kg on slots 0 and 2 (and 1 kg on 1 and 3). Otherwise the
/// masses are 1, 100, 1, 100 kg, which is the inverting arrangement.
fn pressed_stack(even_heavy: bool) -> World {
    let mut w = World {
        bodies: Vec::with_capacity(5),
        props: Vec::with_capacity(5),
        vel: Vec::with_capacity(5),
    };
    w.bodies.push(disc(0.0, 1.0));
    w.props.push(ContactBody {
        friction: 0.0,
        ..ContactBody::STATIC
    });
    w.vel.push([0.0; 3]);
    for i in 0u32..4 {
        let heavy = if even_heavy {
            i.is_multiple_of(2)
        } else {
            !i.is_multiple_of(2)
        };
        let mass = if heavy { 100.0 } else { 1.0 };
        let x = 1.48 + i as f32 * 0.98;
        w.bodies.push(disc(x, 0.5));
        w.props.push(ContactBody {
            restitution: 0.0,
            friction: 0.0,
            max_push_m: 0.25,
            ..ContactBody::with_mass(mass)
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

fn crossed(xs: &[f32]) -> bool {
    xs.windows(2).any(|pair| pair[0] > pair[1])
}

/// Pull every dynamic body toward −X, then one contact pass.
fn pull_step(w: &mut World, grid: &mut DetBroadphase, cfg: &ContactConfig) {
    for ((body, vel), prop) in w.bodies.iter_mut().zip(w.vel.iter_mut()).zip(&w.props) {
        if !prop.is_dynamic() {
            continue;
        }
        vel[0] -= PULL * DT;
        body.pos[0] += vel[0] * DT;
    }
    let mut rams = Vec::new();
    resolve_all(grid, &mut w.bodies, &w.props, &mut w.vel, cfg, &mut rams)
        .expect("the pressed stack stays in range");
}

/// Both 100:1 orders keep spawn order for `HOLD_TICKS` steps: the condition a rigid-stack
/// contract would have to meet. The 1, 100, 1, 100 kg order crosses at step `CROSS_TICK`, so
/// this fails on the one-pass solver and is ignored (ADR-10584).
#[test]
#[ignore = "documented limit (ADR-10584): lockstep contact does not promise rigid-body stacking; the 1/100/1/100 kg pressed stack crosses at step 60"]
fn pressed_stack_100_to_1_does_not_invert() {
    for even_heavy in [true, false] {
        guard();
        let mut w = pressed_stack(even_heavy);
        let mut grid = DetBroadphase::new(BroadphaseConfig::default());
        let cfg = rest_cfg();
        for tick in 0..HOLD_TICKS {
            pull_step(&mut w, &mut grid, &cfg);
            let xs = dynamic_xs(&w);
            assert!(
                !crossed(&xs),
                "even_heavy {even_heavy} crossed at tick {tick}: {xs:?}"
            );
        }
    }
}

/// Masses 100, 1, 100, 1 kg stay in spawn order for `HOLD_TICKS` steps.
#[test]
fn pressed_stack_100_1_100_1_keeps_spawn_order_for_200_ticks() {
    guard();
    let mut w = pressed_stack(true);
    let mut grid = DetBroadphase::new(BroadphaseConfig::default());
    let cfg = rest_cfg();
    for tick in 0..HOLD_TICKS {
        pull_step(&mut w, &mut grid, &cfg);
        let xs = dynamic_xs(&w);
        assert!(!crossed(&xs), "100, 1, 100, 1 kg crossed at tick {tick}: {xs:?}");
    }
}

/// Masses 1, 100, 1, 100 kg keep spawn order through step 59 and are crossed after step 60,
/// at the bit-exact centres in `CROSSED_AT_TICK_60`.
#[test]
fn pressed_stack_100_to_1_crosses_by_tick_60() {
    guard();
    let mut w = pressed_stack(false);
    let mut grid = DetBroadphase::new(BroadphaseConfig::default());
    let cfg = rest_cfg();
    for tick in 0..=CROSS_TICK {
        pull_step(&mut w, &mut grid, &cfg);
        let xs = dynamic_xs(&w);
        let bits: Vec<u32> = xs.iter().map(|x| x.to_bits()).collect();
        if tick < CROSS_TICK {
            assert!(
                !crossed(&xs),
                "crossed early at tick {tick}: {xs:?} bits {bits:?}"
            );
        } else {
            assert!(
                crossed(&xs),
                "tick {CROSS_TICK} should have crossed: {xs:?} bits {bits:?}"
            );
            assert_eq!(
                format!("{xs:?}"),
                CROSSED_AT_TICK_60,
                "tick {CROSS_TICK} centres moved; bits {bits:?}"
            );
        }
    }
}
