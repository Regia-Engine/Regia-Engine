// SPDX-License-Identifier: MPL-2.0
//! The acceptance fixture game (`web_threads_state_matches_single`): a fixed-tick simulation that submits
//! decode jobs from a seeded script, cancels some in the same tick, and folds installed bytes into its
//! state in installation order.
//!
//! Contract the fixture shares with real games on this seam: gameplay may depend on *what* was installed and
//! in *which order*, never on the tick a worker happened to finish (an asset becomes available; the game
//! does not branch on how fast). The simulation runs exactly [`FixtureGame::TICKS`] fixed ticks, then only
//! settles outstanding jobs, so both artifacts reach the same [`FixtureReport`] for the same seed.

use serde::{Deserialize, Serialize};

use crate::decode::{MIX, RLE, rle_encode};
use crate::jobs::{Completion, Executor, JobHandle, JobQueue, Limits};

/// FNV-1a 64 over `bytes`, continuing from `h`.
fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// What both artifacts must agree on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureReport {
    /// The seed.
    pub seed: u64,
    /// Fixed ticks simulated.
    pub ticks: u64,
    /// Hash of the simulation state after the last tick.
    pub sim_hash: u64,
    /// Hash of every installed completion (sequence, kind, bytes) in installation order.
    pub content_hash: u64,
    /// Installed sequence numbers in installation order.
    pub install_order: Vec<u64>,
    /// Sequence numbers the script cancelled.
    pub cancelled: Vec<u64>,
    /// Jobs submitted.
    pub submitted: u64,
}

/// Facts that legitimately differ between artifacts (who ran the jobs), kept out of [`FixtureReport`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureRun {
    /// Distinct executor ids that ran installed jobs (0 = the main thread).
    pub executors: Vec<u32>,
    /// Installed jobs that ran on the main thread.
    pub ran_on_main: u64,
    /// Ticks spent settling after the simulation ended.
    pub settle_ticks: u64,
    /// Result takes deferred because a worker held the lock (main thread never waits).
    pub contended_takes: u64,
}

/// The fixture game.
#[derive(Debug)]
pub struct FixtureGame {
    seed: u64,
    rng: u64,
    tick: u64,
    pos: [i64; 2],
    vel: [i64; 2],
    queue: JobQueue,
    content: u64,
    install_order: Vec<u64>,
    cancelled: Vec<u64>,
    run: FixtureRun,
}

impl FixtureGame {
    /// Fixed ticks simulated.
    pub const TICKS: u64 = 240;

    /// A new game for `seed`.
    pub fn new(seed: u64) -> Self {
        FixtureGame {
            seed,
            rng: seed | 1,
            tick: 0,
            pos: [0, 0],
            vel: [3, -2],
            queue: JobQueue::new(Limits {
                max_in_flight: 256,
                max_input_bytes: 1 << 20,
            }),
            content: FNV_OFFSET,
            install_order: Vec::new(),
            cancelled: Vec::new(),
            run: FixtureRun::default(),
        }
    }

    fn next(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn install(&mut self, c: Completion) {
        self.install_order.push(c.handle.seq);
        self.content = fnv(self.content, &c.handle.seq.to_le_bytes());
        self.content = fnv(self.content, c.kind.as_bytes());
        match &c.result {
            Ok(bytes) => self.content = fnv(self.content, bytes),
            Err(e) => self.content = fnv(self.content, e.code().as_bytes()),
        }
        if !self.run.executors.contains(&c.ran_on) {
            self.run.executors.push(c.ran_on);
            self.run.executors.sort_unstable();
        }
        if c.ran_on == 0 {
            self.run.ran_on_main += 1;
        }
    }

    fn submit_scripted(&mut self, exec: &mut dyn Executor) {
        let r = self.next();
        if !r.is_multiple_of(3) {
            return;
        }
        // Sizes vary over two orders of magnitude so worker completions come back out of order. Reduce in
        // u64 before narrowing: `usize` is 32 bits on wasm32, and narrowing first gave the browser artifacts
        // different payload lengths than the native reference (same order, different bytes).
        let len = 64 + ((r >> 8) % 48_000) as usize;
        let byte = (r >> 40) as u8;
        let handle: Option<JobHandle> = if (r >> 20).is_multiple_of(2) {
            let data: Vec<u8> = (0..len).map(|i| byte.wrapping_add((i / 97) as u8)).collect();
            self.queue.submit(exec, RLE, rle_encode(&data)).ok()
        } else {
            let mut input = vec![1 + ((r >> 50) % 6) as u8];
            input.extend((0..len.min(16_384)).map(|i| byte ^ (i as u8)));
            self.queue.submit(exec, MIX, input).ok()
        };
        // Every fourth draw cancels its own job in the same tick: it may already be running on a worker.
        if let Some(h) = handle
            && (r >> 30).is_multiple_of(4)
            && self.queue.cancel(h)
        {
            self.cancelled.push(h.seq);
        }
    }

    /// One frame: a fixed tick (while the simulation runs), then the executor's cooperative work, then
    /// in-order installation. Returns true once the simulation ended and every job settled.
    pub fn frame(&mut self, exec: &mut dyn Executor) -> bool {
        if self.tick < Self::TICKS {
            self.tick += 1;
            for (p, v) in self.pos.iter_mut().zip(self.vel.iter_mut()) {
                *p += *v;
                if p.abs() > 500 {
                    *v = -*v;
                }
            }
            self.submit_scripted(exec);
        } else {
            self.run.settle_ticks += 1;
        }
        exec.pump();
        let mut done = Vec::new();
        self.queue.install_ready(|c| done.push(c));
        for c in done {
            self.install(c);
        }
        self.tick >= Self::TICKS && self.queue.in_flight() == 0
    }

    /// The agreed state.
    pub fn report(&self) -> FixtureReport {
        let mut sim = fnv(FNV_OFFSET, &self.tick.to_le_bytes());
        for v in self.pos.iter().chain(&self.vel) {
            sim = fnv(sim, &v.to_le_bytes());
        }
        sim = fnv(sim, &self.rng.to_le_bytes());
        FixtureReport {
            seed: self.seed,
            ticks: self.tick,
            sim_hash: sim,
            content_hash: self.content,
            install_order: self.install_order.clone(),
            cancelled: self.cancelled.clone(),
            submitted: self.queue.stats().submitted,
        }
    }

    /// Facts about who ran the jobs.
    pub fn run_facts(&self) -> FixtureRun {
        FixtureRun {
            contended_takes: self.queue.stats().contended_takes,
            ..self.run.clone()
        }
    }

    /// Cancel everything and refuse new jobs (teardown).
    pub fn shutdown(&mut self) {
        self.queue.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::CooperativeExecutor;

    fn run_single(seed: u64, per_pump: usize) -> (FixtureReport, FixtureRun) {
        let mut g = FixtureGame::new(seed);
        let mut ex = CooperativeExecutor::new(per_pump);
        // A fixed frame bound, generous for the settle phase: every pump runs at least one job.
        for _ in 0..(FixtureGame::TICKS * 4) {
            if g.frame(&mut ex) {
                break;
            }
        }
        (g.report(), g.run_facts())
    }

    #[test]
    fn the_script_submits_cancels_and_installs() {
        let (r, run) = run_single(7, 1);
        assert_eq!(r.ticks, FixtureGame::TICKS);
        assert!(r.submitted > 40, "{}", r.submitted);
        assert!(!r.cancelled.is_empty());
        assert_eq!(
            r.install_order.len() as u64 + r.cancelled.len() as u64,
            r.submitted
        );
        assert!(r.install_order.windows(2).all(|w| w[0] < w[1]));
        assert!(r.install_order.iter().all(|s| !r.cancelled.contains(s)));
        assert_eq!(run.executors, vec![0]);
    }

    /// The seed-7 hashes the browser checks compare both wasm artifacts against. Pinned so a script change
    /// that depends on pointer width (`usize` is 32 bits on wasm32) fails here, natively, before a browser
    /// run (for example `(r >> 8) as usize % 48_000`, which narrowed before reducing).
    #[test]
    fn seed_7_report_is_pinned_for_every_target() {
        let (r, _) = run_single(7, 1);
        assert_eq!(r.sim_hash, 7_235_384_590_271_208_844);
        assert_eq!(r.content_hash, 15_691_381_760_754_807_227);
        assert_eq!(r.submitted, 76);
        assert_eq!(r.cancelled.len(), 16);
    }

    #[test]
    fn cooperative_budget_changes_timing_not_state() {
        assert_eq!(run_single(11, 1).0, run_single(11, 64).0);
        assert_ne!(run_single(11, 1).0, run_single(12, 1).0);
    }
}
