// SPDX-License-Identifier: MPL-2.0
//! Ordered encode jobs on the compute pool (ADR-16441).
//!
//! One job per client runs on [`regia_core::tasks`]. Results come back in client
//! index order, so the bytes match a serial encode for any worker count. A time
//! budget never skips a job: it only marks a job whose wait, measured from the
//! start of the batch until that job starts, has already met the budget.
//! Budget `0` is unlimited.

use std::collections::BTreeMap;
use std::time::Instant;

use serde::Serialize;

// The `Resource` derive emits `bevy_ecs::` paths: the prelude re-exports the crate under that name.
#[cfg(feature = "ecs")]
use regia_ecs::prelude::{Resource, bevy_ecs};

use crate::model::NetTick;

/// One encode job, in client index order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EncodeJobSample {
    /// Client index in the batch (`0` is the earliest client).
    pub index: u32,
    /// Nanoseconds inside the job.
    pub work_ns: u64,
    /// Nanoseconds from the batch start until the job started.
    pub wait_ns: u64,
    /// `budget_ns > 0` and [`Self::wait_ns`] was already at least the budget.
    /// The job still ran.
    pub over_budget: bool,
}

impl EncodeJobSample {
    /// A sample for client `index`. `over_budget` is set only when `budget_ns` is positive and
    /// `wait_ns` has already met it.
    #[must_use]
    pub fn measured(index: usize, work_ns: u64, wait_ns: u64, budget_ns: u64) -> Self {
        Self {
            index: u32::try_from(index).unwrap_or(u32::MAX),
            work_ns,
            wait_ns,
            over_budget: budget_ns > 0 && wait_ns >= budget_ns,
        }
    }
}

/// Work and wait of one encode batch (ADR-16441).
///
/// `work_ns` and `wait_ns` are sums over [`Self::samples`]. `wall_ns` is the batch's elapsed
/// time. `over_budget` counts samples whose wait met a positive budget. Every sample is present:
/// a budget does not drop a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct EncodeJobReport {
    /// Workers the batch was spread over (`1` when it ran on the calling thread).
    pub workers: u32,
    /// Jobs that ran.
    pub jobs: u32,
    /// The budget passed to the batch, nanoseconds. `0` is unlimited.
    pub budget_ns: u64,
    /// Sum of each job's own time.
    pub work_ns: u64,
    /// Sum of each job's wait from the batch start.
    pub wait_ns: u64,
    /// The batch, start to finish.
    pub wall_ns: u64,
    /// Jobs whose wait had already met a positive [`Self::budget_ns`].
    pub over_budget: u32,
    /// One sample per job, in client index order.
    pub samples: Vec<EncodeJobSample>,
}

impl EncodeJobReport {
    /// Builds a report from samples already in client index order.
    #[must_use]
    pub fn from_samples(workers: usize, budget_ns: u64, wall_ns: u64, samples: Vec<EncodeJobSample>) -> Self {
        let mut work_ns = 0u64;
        let mut wait_ns = 0u64;
        let mut over_budget = 0u32;
        for sample in &samples {
            work_ns = work_ns.saturating_add(sample.work_ns);
            wait_ns = wait_ns.saturating_add(sample.wait_ns);
            if sample.over_budget {
                over_budget = over_budget.saturating_add(1);
            }
        }
        Self {
            workers: u32::try_from(workers).unwrap_or(u32::MAX),
            jobs: u32::try_from(samples.len()).unwrap_or(u32::MAX),
            budget_ns,
            work_ns,
            wait_ns,
            wall_ns,
            over_budget,
            samples,
        }
    }
}

fn nanos(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

fn one_job<T, R, F>(
    start: Instant,
    budget_ns: u64,
    index: usize,
    item: &mut T,
    job: &F,
) -> (EncodeJobSample, R)
where
    F: Fn(usize, &mut T) -> R,
{
    let wait_ns = nanos(start);
    let work_at = Instant::now();
    let result = job(index, item);
    let sample = EncodeJobSample::measured(index, nanos(work_at), wait_ns, budget_ns);
    (sample, result)
}

/// Runs `job` once per item and returns the results in index order, with the batch's report.
///
/// `workers` of `0` or `1`, or a single item, runs every job on the calling thread. Otherwise
/// the items are split into `workers` contiguous chunks on the compute pool
/// (`len.div_ceil(workers)` items per chunk). [`regia_core::tasks::par_chunks_mut`] returns those
/// chunks in order, and each chunk's jobs run in index order, so the flattened results match a
/// serial run. A positive `budget_ns` never skips a job.
pub fn run_ordered<T, R, F>(
    items: &mut [T],
    workers: usize,
    budget_ns: u64,
    job: F,
) -> (Vec<R>, EncodeJobReport)
where
    T: Send,
    R: Send + 'static,
    F: Fn(usize, &mut T) -> R + Send + Sync,
{
    let start = Instant::now();
    let n = items.len();
    let serial = workers <= 1 || n <= 1;
    let used = if serial { 1 } else { workers.min(n).max(1) };
    let pairs: Vec<(EncodeJobSample, R)> = if serial {
        let mut out = Vec::with_capacity(n);
        for (index, item) in items.iter_mut().enumerate() {
            out.push(one_job(start, budget_ns, index, item, &job));
        }
        out
    } else {
        let chunk = n.div_ceil(workers);
        let parts = regia_core::tasks::par_chunks_mut(items, chunk, |chunk_index, part| {
            let mut out = Vec::with_capacity(part.len());
            for (local, item) in part.iter_mut().enumerate() {
                let index = chunk_index * chunk + local;
                out.push(one_job(start, budget_ns, index, item, &job));
            }
            out
        });
        parts.into_iter().flatten().collect()
    };
    let wall_ns = nanos(start);
    let mut results = Vec::with_capacity(pairs.len());
    let mut samples = Vec::with_capacity(pairs.len());
    for (sample, result) in pairs {
        samples.push(sample);
        results.push(result);
    }
    let report = EncodeJobReport::from_samples(used, budget_ns, wall_ns, samples);
    (results, report)
}

/// One published [`EncodeJobReport`] in [`NetEncodeJobs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EncodeJobsEntry {
    /// The game tick the host published at.
    pub tick: u32,
    /// How many times this label was published (`1` on the first publish).
    pub publishes: u64,
    /// The encode-job report.
    pub report: EncodeJobReport,
}

/// Encode-job reports a host publishes for agents (`net.encode_jobs`, ADR-16441).
///
/// External replication lives in the game's process, not in an ECS world, so the engine cannot
/// find it. The host calls [`crate::external_replication::ExternalReplication::publish_encode_jobs`]
/// (or [`Self::publish`]) under a label. An ECS server's report is read from
/// `ServerReplication` directly and is not stored here. An ECS resource with the `ecs` feature;
/// a plain value without.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct NetEncodeJobs {
    entries: BTreeMap<String, EncodeJobsEntry>,
}

impl NetEncodeJobs {
    /// The most labels kept. A new label past it is refused; an existing one still refreshes.
    pub const MAX_LABELS: usize = 16;

    /// Stores `report` as the newest snapshot of `label`, taken at `tick`. Returns `false` (and
    /// stores nothing) for a new label when [`Self::MAX_LABELS`] labels are already held.
    pub fn publish(&mut self, label: &str, tick: NetTick, report: EncodeJobReport) -> bool {
        if let Some(entry) = self.entries.get_mut(label) {
            entry.tick = tick.0;
            entry.publishes += 1;
            entry.report = report;
            return true;
        }
        if self.entries.len() >= Self::MAX_LABELS {
            return false;
        }
        self.entries.insert(
            label.to_owned(),
            EncodeJobsEntry {
                tick: tick.0,
                publishes: 1,
                report,
            },
        );
        true
    }

    /// The newest snapshot of `label`.
    #[must_use]
    pub fn get(&self, label: &str) -> Option<&EncodeJobsEntry> {
        self.entries.get(label)
    }

    /// Every published snapshot, by label.
    #[must_use]
    pub fn entries(&self) -> &BTreeMap<String, EncodeJobsEntry> {
        &self.entries
    }

    /// Forgets `label`. `false` when it was not published.
    pub fn remove(&mut self, label: &str) -> bool {
        self.entries.remove(label).is_some()
    }

    /// The number of published labels.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No label is published.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(mut x: u64) -> u64 {
        for _ in 0..20_000 {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            x = std::hint::black_box(x);
        }
        x
    }

    /// A pure per-index encode is the same bytes at 1, 2, 4 and 8 workers.
    #[test]
    fn bytes_match_across_worker_counts() {
        let seeds: Vec<u64> = (0..17).map(|i| 0x00e1_c0de_u64.wrapping_mul(i + 3)).collect();
        let encode = |index: usize, seed: &mut u64| -> Vec<u8> {
            let mixed = mix(seed.wrapping_add(index as u64));
            *seed = mixed;
            mixed.to_le_bytes().to_vec()
        };
        let mut serial_items = seeds.clone();
        let (serial, serial_report) = run_ordered(&mut serial_items, 1, 0, encode);
        assert_eq!(serial_report.workers, 1);
        assert_eq!(serial_report.jobs, 17);
        assert_eq!(serial_report.over_budget, 0);
        assert!(
            serial_report
                .samples
                .iter()
                .enumerate()
                .all(|(i, s)| s.index == i as u32)
        );
        assert!(serial_report.samples.iter().all(|s| !s.over_budget));
        for workers in [2usize, 4, 8] {
            let mut items = seeds.clone();
            let (parallel, report) = run_ordered(&mut items, workers, 0, encode);
            assert_eq!(parallel, serial, "{workers} workers");
            assert_eq!(items, serial_items, "{workers} workers wrote the same slots");
            assert_eq!(report.jobs, 17);
            assert_eq!(report.over_budget, 0);
            assert!(
                report
                    .samples
                    .iter()
                    .enumerate()
                    .all(|(i, s)| s.index == i as u32)
            );
        }
    }

    #[test]
    fn a_zero_budget_is_not_over_budget() {
        let mut items: Vec<u32> = (0..8).collect();
        let (out, report) = run_ordered(&mut items, 1, 0, |index, value| {
            let _ = mix(u64::from(*value));
            index as u32
        });
        assert_eq!(out, (0..8).collect::<Vec<_>>());
        assert_eq!(report.budget_ns, 0);
        assert_eq!(report.over_budget, 0);
        assert!(report.samples.iter().all(|s| !s.over_budget));
        assert_eq!(report.samples.len(), 8);
    }

    /// A positive budget counts jobs whose wait already met it, and still returns every result.
    #[test]
    fn a_positive_budget_counts_over_budget_without_dropping_jobs() {
        let mut items: Vec<u32> = (0..6).collect();
        let (out, report) = run_ordered(&mut items, 1, 1, |index, value| {
            let _ = mix(u64::from(*value).wrapping_add(index as u64));
            *value
        });
        assert_eq!(out, (0..6).collect::<Vec<_>>());
        assert_eq!(report.jobs, 6);
        assert_eq!(report.samples.len(), 6);
        let marked = report.samples.iter().filter(|s| s.over_budget).count();
        assert_eq!(marked as u32, report.over_budget);
        for sample in &report.samples {
            assert_eq!(sample.over_budget, sample.wait_ns >= 1);
        }
        // Later serial jobs wait out the earlier jobs' work, so the last wait is not the first.
        let first = report.samples[0].wait_ns;
        let last = report.samples[5].wait_ns;
        assert!(
            last > first,
            "wait did not grow across serial jobs ({first} then {last})"
        );
        assert!(report.over_budget >= 1);
    }

    #[test]
    fn publish_keeps_sixteen_labels_and_refreshes_an_existing_one() {
        let mut published = NetEncodeJobs::default();
        let report = EncodeJobReport {
            jobs: 3,
            ..EncodeJobReport::default()
        };
        for i in 0..NetEncodeJobs::MAX_LABELS {
            assert!(published.publish(&format!("c{i}"), NetTick(1), report.clone()));
        }
        assert!(!published.publish("extra", NetTick(2), report.clone()));
        assert!(published.publish("c0", NetTick(9), report.clone()));
        assert_eq!(published.len(), NetEncodeJobs::MAX_LABELS);
        let entry = published.get("c0").expect("c0");
        assert_eq!(entry.tick, 9);
        assert_eq!(entry.publishes, 2);
        assert_eq!(entry.report.jobs, 3);
        assert!(published.remove("c0"));
        assert!(published.get("c0").is_none());
    }
}
