// SPDX-License-Identifier: MPL-2.0
//! Service 8: effect emitters (tracers, muzzle flashes, blasts) on the CPU side.
//!
//! Each emitter owns a fixed particle pool and draws its random numbers from a generator seeded
//! by the emitter index and the tick, never from a shared stream, so births are the same whichever
//! worker steps the emitter. A step births, integrates and expires particles; the digest folds
//! each emitter's live count and particle positions in emitter order.

use crate::{Digest, Exec, Kernel, Rng, Shape, ordered_map};

/// Particles per emitter pool.
const POOL: usize = 32;

/// One particle.
#[derive(Debug, Clone, Copy, Default)]
struct Particle {
    pos: [f32; 3],
    vel: [f32; 3],
    life: f32,
}

/// One emitter.
#[derive(Debug, Clone)]
struct Emitter {
    seed: u64,
    origin: [f32; 3],
    rate: u32,
    particles: [Particle; POOL],
}

/// The effects workload.
pub struct Vfx {
    emitters: Vec<Emitter>,
}

impl Vfx {
    /// One emitter per shot plus one blast per four shots.
    pub fn new(shape: &Shape, seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0x08);
        let count = shape.shots + shape.shots / 4;
        let emitters = (0..count)
            .map(|i| Emitter {
                seed: seed ^ ((i as u64) << 20),
                origin: [
                    rng.range(-800.0, 800.0),
                    rng.range(0.0, 40.0),
                    rng.range(-800.0, 800.0),
                ],
                rate: if i < shape.shots { 2 } else { 6 },
                particles: [Particle::default(); POOL],
            })
            .collect();
        Vfx { emitters }
    }
}

/// One emitter step: expire, integrate with gravity and drag, then birth into free slots.
fn step_emitter(e: &mut Emitter, tick: u32) -> (u32, [f32; 3]) {
    let dt = 1.0 / 60.0;
    let mut rng = Rng::new(e.seed ^ u64::from(tick).wrapping_mul(0x9e37_79b9));
    let mut births = e.rate;
    let mut live = 0u32;
    let mut sum = [0.0f32; 3];
    for p in &mut e.particles {
        if p.life > 0.0 {
            p.life -= dt;
        }
        if p.life > 0.0 {
            p.vel[1] -= 9.81 * dt;
            for (x, v) in p.pos.iter_mut().zip(p.vel.iter_mut()) {
                *v *= 0.98;
                *x += *v * dt;
            }
        } else if births > 0 {
            births -= 1;
            *p = Particle {
                pos: e.origin,
                vel: [rng.range(-6.0, 6.0), rng.range(2.0, 12.0), rng.range(-6.0, 6.0)],
                life: rng.range(0.2, 1.2),
            };
        } else {
            continue;
        }
        live += 1;
        for (s, x) in sum.iter_mut().zip(p.pos) {
            *s += x;
        }
    }
    (live, sum)
}

impl Kernel for Vfx {
    fn items(&self) -> usize {
        self.emitters.len()
    }

    fn step(&mut self, tick: u32, exec: Exec) -> Result<Digest, String> {
        let out = ordered_map(&mut self.emitters, exec, |_, e| step_emitter(e, tick));
        let mut digest = Digest::default();
        for (live, sum) in out {
            digest.push(u64::from(live));
            for v in sum {
                digest.push_f32(v);
            }
        }
        Ok(digest)
    }
}
