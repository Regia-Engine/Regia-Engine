// SPDX-License-Identifier: MPL-2.0
//! Contract benches for the nine parallel engine services a large match needs (ADR-16260,
//! `book/agents/parallel-engine-services.md`).
//!
//! Each service keeps two copies of the same seeded workload. Every tick the serial copy runs its
//! batch in submitted order on the calling thread and the parallel copy runs the same batch on the
//! engine's compute pool ([`regia_core::tasks::par_chunks_mut`]), which hands results back by
//! submitted index. Both copies fold their outputs into a 64-bit digest; a tick whose digests
//! differ is a contract failure. Times are wall clock per tick, reported as median and p95.
//!
//! The workload sizes come from [`Shape::for_units`]: per-tick counts measured at 200 and 400
//! units, interpolated linearly for other counts.

use std::time::Instant;

use serde::Serialize;

pub mod services;

pub use services::Service;

/// How a batch runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exec {
    /// In submitted order on the calling thread: the reference.
    Serial,
    /// On the compute pool in chunks of `chunk` items, results merged by submitted index.
    Parallel {
        /// Items per chunk (at least 1).
        chunk: usize,
    },
}

impl Exec {
    /// The chunk size that splits `items` into about four chunks per worker.
    pub fn parallel_for(items: usize, workers: usize) -> Self {
        Exec::Parallel {
            chunk: items.div_ceil(workers.max(1) * 4).max(1),
        }
    }
}

/// Runs `f(index, item)` for every item and returns the results by submitted index, in serial or
/// on the compute pool. This is the ordered parallel map every service below is built on.
pub fn ordered_map<T, R, F>(items: &mut [T], exec: Exec, f: F) -> Vec<R>
where
    T: Send,
    R: Send + 'static,
    F: Fn(usize, &mut T) -> R + Send + Sync,
{
    match exec {
        Exec::Serial => items.iter_mut().enumerate().map(|(i, t)| f(i, t)).collect(),
        Exec::Parallel { chunk } => {
            let chunk = chunk.max(1);
            let parts = regia_core::tasks::par_chunks_mut(items, chunk, |c, part| {
                part.iter_mut()
                    .enumerate()
                    .map(|(j, t)| f(c * chunk + j, t))
                    .collect::<Vec<R>>()
            });
            parts.into_iter().flatten().collect()
        }
    }
}

/// A 64-bit digest folded in submitted order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Digest(pub u64);

impl Default for Digest {
    fn default() -> Self {
        Digest(0x243f_6a88_85a3_08d3)
    }
}

impl Digest {
    /// Folds one word.
    pub fn push(&mut self, word: u64) {
        self.0 = mix(self.0 ^ word.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    }

    /// Folds an `f32` by its bits.
    pub fn push_f32(&mut self, v: f32) {
        self.push(u64::from(v.to_bits()));
    }
}

/// The splitmix64 finaliser.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A seeded generator (splitmix64), so every workload is the same on every machine.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    /// A generator from a seed.
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix(self.0)
    }

    /// A value in `[0, 1)` with 24 random bits.
    pub fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// A value in `[lo, hi)`.
    pub fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    /// An index in `[0, n)` (`n` at least 1).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n.max(1) as u64) as usize
    }
}

/// Per-tick work counts of one match size.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Shape {
    /// Units (craft) in the match.
    pub units: usize,
    /// Collision bodies per tick.
    pub bodies: usize,
    /// Narrow-phase hull tests per tick.
    pub narrow_tests: usize,
    /// Live shots per tick.
    pub shots: usize,
    /// Nearest-object script queries per tick.
    pub nearest_object: usize,
    /// Nearest-enemy script queries per tick.
    pub nearest_enemy: usize,
    /// Radius script queries per tick.
    pub radius: usize,
    /// Aim (cone) checks per tick.
    pub aim: usize,
    /// Sight (segment) checks per tick.
    pub sight: usize,
    /// Transform hierarchy nodes per frame.
    pub transform_nodes: usize,
    /// Draw-list input instances per frame.
    pub instances: usize,
    /// Distinct meshes in the draw list.
    pub meshes: usize,
    /// Distinct materials in the draw list.
    pub materials: usize,
    /// Script VMs ticked per tick.
    pub vms: usize,
    /// Snapshot recipients per send.
    pub recipients: usize,
}

/// The measured counts at 200 and 400 units, `(at 200, at 400)`.
mod anchors {
    pub const BODIES: (f64, f64) = (347.0, 594.0);
    pub const NARROW_TESTS: (f64, f64) = (482.0, 1882.0);
    pub const SHOTS: (f64, f64) = (101.0, 108.0);
    pub const NEAREST_OBJECT: (f64, f64) = (35.7, 65.7);
    pub const NEAREST_ENEMY: (f64, f64) = (45.5, 47.0);
    pub const RADIUS: (f64, f64) = (3.5, 3.5);
    pub const AIM: (f64, f64) = (73.0, 135.0);
    pub const SIGHT: (f64, f64) = (330.0, 744.0);
    pub const TRANSFORM_NODES: (f64, f64) = (3218.0, 4165.0);
    pub const INSTANCES: (f64, f64) = (2903.0, 3677.0);
    pub const MESHES: (f64, f64) = (251.0, 292.0);
    pub const MATERIALS: (f64, f64) = (106.0, 139.0);
}

/// Linear in `units` through the two anchors, rounded, at least 1.
fn lerp(units: usize, (a, b): (f64, f64)) -> usize {
    let t = (units as f64 - 200.0) / 200.0;
    (a + (b - a) * t).round().max(1.0) as usize
}

impl Shape {
    /// The shape of a match with `units` units.
    pub fn for_units(units: usize) -> Self {
        let units = units.max(1);
        Shape {
            units,
            bodies: lerp(units, anchors::BODIES),
            narrow_tests: lerp(units, anchors::NARROW_TESTS),
            shots: lerp(units, anchors::SHOTS),
            nearest_object: lerp(units, anchors::NEAREST_OBJECT),
            nearest_enemy: lerp(units, anchors::NEAREST_ENEMY),
            radius: lerp(units, anchors::RADIUS),
            aim: lerp(units, anchors::AIM),
            sight: lerp(units, anchors::SIGHT),
            transform_nodes: lerp(units, anchors::TRANSFORM_NODES),
            instances: lerp(units, anchors::INSTANCES),
            meshes: lerp(units, anchors::MESHES),
            materials: lerp(units, anchors::MATERIALS),
            vms: 14,
            recipients: 14,
        }
    }
}

/// One step of a service's workload: runs tick `tick`'s batch and returns its digest.
pub trait Kernel: Send {
    /// Batch items this kernel submits per tick.
    fn items(&self) -> usize;
    /// Runs one tick.
    ///
    /// # Errors
    ///
    /// A message when the engine call under test fails (a script error, an encoder error).
    fn step(&mut self, tick: u32, exec: Exec) -> Result<Digest, String>;
}

/// Options of one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOptions {
    /// Measured ticks.
    pub ticks: u32,
    /// Unmeasured ticks before them (still parity-checked).
    pub warmup: u32,
    /// Compute pool workers, used to size the chunks.
    pub workers: usize,
    /// Workload seed.
    pub seed: u64,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            ticks: 60,
            warmup: 10,
            workers: 4,
            seed: 0x5eed_c0de,
        }
    }
}

/// One result row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    /// Service id.
    pub service: &'static str,
    /// Units of the shape.
    pub units: usize,
    /// Batch items per tick.
    pub items: usize,
    /// Compute pool workers.
    pub workers: usize,
    /// Measured ticks.
    pub ticks: u32,
    /// Serial reference, median ms per tick.
    pub serial_median_ms: f64,
    /// Serial reference, p95 ms per tick.
    pub serial_p95_ms: f64,
    /// Parallel run, median ms per tick.
    pub parallel_median_ms: f64,
    /// Parallel run, p95 ms per tick.
    pub parallel_p95_ms: f64,
    /// Every tick's digests matched (warm-up ticks included).
    pub parity: bool,
    /// The first tick whose digests differed.
    pub first_mismatch: Option<u32>,
}

impl Row {
    /// Serial median over parallel median.
    pub fn speedup(&self) -> f64 {
        if self.parallel_median_ms > 0.0 {
            self.serial_median_ms / self.parallel_median_ms
        } else {
            0.0
        }
    }
}

/// The `q` quantile (0..=1) of `samples` by nearest rank; 0 when empty.
pub fn quantile(samples: &[f64], q: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (q.clamp(0.0, 1.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Runs `service` at `shape` and returns its row.
///
/// # Errors
///
/// A message when building the workload or a tick fails, when no tick would be measured, and when the tick count does
/// not fit in 32 bits.
pub fn run(service: Service, shape: &Shape, options: RunOptions) -> Result<Row, String> {
    if options.ticks == 0 {
        return Err("a run needs at least 1 measured tick".into());
    }
    let last = options.warmup.checked_add(options.ticks).ok_or_else(|| {
        format!(
            "{} warm-up and {} measured ticks are too many",
            options.warmup, options.ticks
        )
    })?;
    let mut serial = service.build(shape, options.seed)?;
    let mut parallel = service.build(shape, options.seed)?;
    let items = serial.items();
    let exec = Exec::parallel_for(items, options.workers);
    let mut serial_ms = Vec::with_capacity(options.ticks as usize);
    let mut parallel_ms = Vec::with_capacity(options.ticks as usize);
    let mut first_mismatch = None;
    for tick in 0..last {
        // Alternate which copy runs first so neither always sees a warm cache.
        let (s, p, ts, tp) = if tick % 2 == 0 {
            let (s, ts) = timed(|| serial.step(tick, Exec::Serial))?;
            let (p, tp) = timed(|| parallel.step(tick, exec))?;
            (s, p, ts, tp)
        } else {
            let (p, tp) = timed(|| parallel.step(tick, exec))?;
            let (s, ts) = timed(|| serial.step(tick, Exec::Serial))?;
            (s, p, ts, tp)
        };
        if s != p && first_mismatch.is_none() {
            first_mismatch = Some(tick);
        }
        if tick >= options.warmup {
            serial_ms.push(ts);
            parallel_ms.push(tp);
        }
    }
    Ok(Row {
        service: service.id(),
        units: shape.units,
        items,
        workers: options.workers,
        ticks: options.ticks,
        serial_median_ms: quantile(&serial_ms, 0.5),
        serial_p95_ms: quantile(&serial_ms, 0.95),
        parallel_median_ms: quantile(&parallel_ms, 0.5),
        parallel_p95_ms: quantile(&parallel_ms, 0.95),
        parity: first_mismatch.is_none(),
        first_mismatch,
    })
}

/// Runs `f` and returns its value with the elapsed milliseconds.
fn timed(f: impl FnOnce() -> Result<Digest, String>) -> Result<(Digest, f64), String> {
    let start = Instant::now();
    let digest = f()?;
    Ok((digest, start.elapsed().as_secs_f64() * 1000.0))
}

/// The rows as one fixed-width table.
pub fn table(rows: &[Row]) -> String {
    let mut out = String::from(
        "| service | units | items/tick | workers | serial med | serial p95 | parallel med | parallel p95 | speedup | parity |\n\
         |---|---:|---:|---:|---:|---:|---:|---:|---:|---|\n",
    );
    for r in rows {
        let parity = match r.first_mismatch {
            None => "ok".to_string(),
            Some(t) => format!("FAIL at tick {t}"),
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.2}x | {} |\n",
            r.service,
            r.units,
            r.items,
            r.workers,
            r.serial_median_ms,
            r.serial_p95_ms,
            r.parallel_median_ms,
            r.parallel_p95_ms,
            r.speedup(),
            parity
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_hits_both_anchors() {
        let a = Shape::for_units(200);
        let b = Shape::for_units(400);
        assert_eq!((a.bodies, b.bodies), (347, 594));
        assert_eq!((a.narrow_tests, b.narrow_tests), (482, 1882));
        assert_eq!((a.transform_nodes, b.transform_nodes), (3218, 4165));
        assert_eq!((a.instances, b.instances), (2903, 3677));
        assert_eq!((a.sight, b.sight), (330, 744));
        assert_eq!(a.recipients, 14);
    }

    #[test]
    fn quantiles_by_nearest_rank() {
        let s: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(quantile(&s, 0.5), 10.0);
        assert_eq!(quantile(&s, 0.95), 19.0);
        assert_eq!(quantile(&[], 0.5), 0.0);
    }

    #[test]
    fn ordered_map_keeps_submitted_order() {
        let mut items: Vec<u32> = (0..1000).collect();
        let serial = ordered_map(&mut items, Exec::Serial, |i, v| (i as u64) * 3 + u64::from(*v));
        let parallel = ordered_map(&mut items, Exec::Parallel { chunk: 7 }, |i, v| {
            (i as u64) * 3 + u64::from(*v)
        });
        assert_eq!(serial, parallel);
    }

    #[test]
    fn digest_is_order_sensitive() {
        let mut a = Digest::default();
        a.push(1);
        a.push(2);
        let mut b = Digest::default();
        b.push(2);
        b.push(1);
        assert_ne!(a, b);
    }
}
