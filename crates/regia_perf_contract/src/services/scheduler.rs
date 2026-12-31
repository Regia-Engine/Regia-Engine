// SPDX-License-Identifier: MPL-2.0
//! Service 1: an ordered parallel map with a serial commit.
//!
//! Every unit reads last tick's positions (the shared read set), scores a fixed list of candidate
//! targets and proposes a velocity. The proposals come back by unit index and are committed in
//! unit order, so the parallel run writes exactly what the serial loop writes.

use crate::{Digest, Exec, Kernel, Rng, Shape, ordered_map};

/// Candidate targets each unit scores per tick.
const CANDIDATES: usize = 16;

/// One unit's private state.
#[derive(Debug, Clone)]
struct Unit {
    pos: [f32; 2],
    vel: [f32; 2],
    team: u8,
    candidates: [u32; CANDIDATES],
}

/// The scheduler workload.
pub struct Scheduler {
    units: Vec<Unit>,
    positions: Vec<[f32; 2]>,
}

impl Scheduler {
    /// `shape.units` units with seeded positions and candidate lists.
    pub fn new(shape: &Shape, seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0x01);
        let n = shape.units;
        let units: Vec<Unit> = (0..n)
            .map(|i| {
                let mut candidates = [0u32; CANDIDATES];
                for c in &mut candidates {
                    *c = rng.below(n) as u32;
                }
                Unit {
                    pos: [rng.range(-800.0, 800.0), rng.range(-800.0, 800.0)],
                    vel: [0.0; 2],
                    team: (i % 2) as u8,
                    candidates,
                }
            })
            .collect();
        let positions = units.iter().map(|u| u.pos).collect();
        Scheduler { units, positions }
    }
}

/// The unit's proposal: the best enemy candidate (nearest, ties to the earlier candidate) and a
/// velocity towards it with a separation push from the nearest friend.
fn propose(unit: &Unit, positions: &[[f32; 2]], teams: impl Fn(usize) -> u8) -> [f32; 2] {
    let mut best: Option<(f32, [f32; 2])> = None;
    let mut push = [0.0f32; 2];
    let mut push_d = f32::INFINITY;
    for &c in &unit.candidates {
        let p = positions[c as usize];
        let d = [p[0] - unit.pos[0], p[1] - unit.pos[1]];
        let d2 = d[0] * d[0] + d[1] * d[1];
        if teams(c as usize) != unit.team {
            if best.is_none_or(|(b, _)| d2 < b) {
                best = Some((d2, d));
            }
        } else if d2 > 0.0 && d2 < push_d {
            push_d = d2;
            push = d;
        }
    }
    let mut v = [0.0f32; 2];
    if let Some((d2, d)) = best {
        let len = d2.sqrt().max(1e-3);
        v = [d[0] / len * 12.0, d[1] / len * 12.0];
    }
    if push_d < 400.0 {
        let len = push_d.sqrt().max(1e-3);
        v[0] -= push[0] / len * 4.0;
        v[1] -= push[1] / len * 4.0;
    }
    v
}

impl Kernel for Scheduler {
    fn items(&self) -> usize {
        self.units.len()
    }

    fn step(&mut self, _tick: u32, exec: Exec) -> Result<Digest, String> {
        let positions = &self.positions;
        let teams = |i: usize| (i % 2) as u8;
        let proposals = ordered_map(&mut self.units, exec, |_, unit| propose(unit, positions, teams));
        // Ordered commit: unit order, one writer.
        let mut digest = Digest::default();
        let dt = 1.0 / 60.0;
        for (i, (unit, v)) in self.units.iter_mut().zip(proposals).enumerate() {
            unit.vel = [unit.vel[0] * 0.9 + v[0] * 0.1, unit.vel[1] * 0.9 + v[1] * 0.1];
            unit.pos = [unit.pos[0] + unit.vel[0] * dt, unit.pos[1] + unit.vel[1] * dt];
            self.positions[i] = unit.pos;
            digest.push_f32(unit.pos[0]);
            digest.push_f32(unit.pos[1]);
        }
        Ok(digest)
    }
}
