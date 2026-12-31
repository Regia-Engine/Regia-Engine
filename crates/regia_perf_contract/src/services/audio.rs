// SPDX-License-Identifier: MPL-2.0
//! Service 7: audio voice scoring and selection.
//!
//! Every sound candidate (unit engines, shots, one-shot impacts) is scored in parallel against
//! the listener: distance attenuation, gain, stereo pan and a priority. Selection is serial and
//! stable: candidates sort by score, highest first, ties by submitted index, and the first
//! [`VOICES`] win. Equal scores therefore pick the same voices however the scoring was split.

use crate::{Digest, Exec, Kernel, Rng, Shape, ordered_map};

/// Voices mixed at once.
pub const VOICES: usize = 32;

/// One sound candidate.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    pos: [f32; 3],
    vel: [f32; 3],
    base_gain: f32,
    priority: u8,
}

/// One candidate's score.
#[derive(Debug, Clone, Copy)]
struct Scored {
    score: f32,
    gain: f32,
    pan: f32,
}

/// The audio workload.
pub struct Audio {
    candidates: Vec<Candidate>,
    listener: [f32; 3],
    rng: Rng,
}

impl Audio {
    /// One engine loop per unit, one sound per shot and a one-shot impact per two shots.
    pub fn new(shape: &Shape, seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0x07);
        let count = shape.units + shape.shots + shape.shots / 2;
        let candidates = (0..count)
            .map(|i| Candidate {
                pos: [
                    rng.range(-800.0, 800.0),
                    rng.range(0.0, 60.0),
                    rng.range(-800.0, 800.0),
                ],
                vel: [rng.range(-8.0, 8.0), 0.0, rng.range(-8.0, 8.0)],
                base_gain: rng.range(0.2, 1.0),
                priority: if i < shape.units { 1 } else { 2 },
            })
            .collect();
        Audio {
            candidates,
            listener: [0.0, 20.0, 0.0],
            rng,
        }
    }
}

/// Inverse-distance attenuation clamped at the reference distance, pan from the listener's
/// right axis (+x), and a score that weights priority above loudness.
fn score(c: &Candidate, listener: [f32; 3]) -> Scored {
    let d = [
        c.pos[0] - listener[0],
        c.pos[1] - listener[1],
        c.pos[2] - listener[2],
    ];
    let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    let gain = c.base_gain * (10.0 / dist.max(10.0));
    let pan = if dist > 1e-3 {
        (d[0] / dist).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    Scored {
        score: f32::from(c.priority) + gain,
        gain,
        pan,
    }
}

impl Kernel for Audio {
    fn items(&self) -> usize {
        self.candidates.len()
    }

    fn step(&mut self, _tick: u32, exec: Exec) -> Result<Digest, String> {
        let dt = 1.0 / 60.0;
        for c in &mut self.candidates {
            for (x, v) in c.pos.iter_mut().zip(c.vel) {
                *x += v * dt;
            }
            c.base_gain = (c.base_gain + self.rng.range(-0.02, 0.02)).clamp(0.05, 1.0);
        }
        let listener = self.listener;
        let scored = ordered_map(&mut self.candidates, exec, |_, c| score(c, listener));
        // Stable selection on the calling thread.
        let mut order: Vec<u32> = (0..scored.len() as u32).collect();
        order.sort_by(|&a, &b| {
            scored[b as usize]
                .score
                .total_cmp(&scored[a as usize].score)
                .then(a.cmp(&b))
        });
        let mut digest = Digest::default();
        for &i in order.iter().take(VOICES) {
            let s = scored[i as usize];
            digest.push(u64::from(i));
            digest.push_f32(s.gain);
            digest.push_f32(s.pan);
        }
        Ok(digest)
    }
}
