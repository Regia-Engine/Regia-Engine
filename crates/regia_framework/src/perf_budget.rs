// SPDX-License-Identifier: MPL-2.0
//! Frame-time budgets for a recorded replay (ADR-16866): the `[perf_budget]` table of `Regia.toml`,
//! the statistics over the replayed frames and the verdict.
//!
//! ```toml
//! [perf_budget]
//! replay = "tests/replays/lap.frec"   # input recording, relative to the project
//! p95_ms = 16.6                       # at least one of the three limits
//! p99_ms = 25.0
//! max_ms = 50.0
//! warmup_frames = 120                 # leading frames left out of the statistics
//! settings = "Medium"                 # render profile preset for the run
//! ```
//!
//! Nothing here reads a clock: a host measures the frames (`play.replay_budget`,
//! `cargo xtask replay-budget`) and hands them over as [`FrameSample`]s, so the statistics and the
//! verdict are the same function of the same series everywhere.
//!
//! - A frame's **work time** ([`FrameSample::work_ms`]) is the larger of its CPU and GPU times. The
//!   two run in parallel, so the longer one bounds the frame rate; without a GPU sample it is the
//!   CPU time.
//! - Percentiles are **nearest rank** ([`nearest_rank`]): always a measured frame, never an
//!   interpolated value.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The `format` field of a [`BudgetReport`].
pub const REPORT_FORMAT: &str = "regia-replay-budget";
/// The `version` field of a [`BudgetReport`].
pub const REPORT_VERSION: u32 = 1;
/// Leading frames left out when the budget does not say.
pub const DEFAULT_WARMUP_FRAMES: u32 = 120;
/// Render size of a headless run when the budget does not say.
pub const DEFAULT_RESOLUTION: [u32; 2] = [1920, 1080];
/// Frames listed in [`BudgetReport::worst`].
pub const WORST_FRAMES: usize = 5;
/// Spans kept per frame and time source.
pub const TOP_SPANS: usize = 5;

/// Why a budget or a series cannot be used.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PerfBudgetError {
    /// The table does not parse: a wrong type, or a key it does not have.
    #[error("[perf_budget]: {0}")]
    Parse(String),
    /// The manifest could not be read.
    #[error("{0}")]
    Io(String),
    /// `replay` is missing or empty.
    #[error("[perf_budget]: `replay` is missing: name the input recording, relative to the project")]
    NoReplay,
    /// None of the three limits is set, so the check could never fail.
    #[error("[perf_budget]: no limit set: give at least one of `p95_ms`, `p99_ms`, `max_ms`")]
    NoLimit,
    /// A limit that is not a finite positive number.
    #[error("[perf_budget]: `{key}` = {value} is not a positive number of milliseconds")]
    BadLimit {
        /// The key.
        key: &'static str,
        /// Its value.
        value: f64,
    },
    /// A zero render size.
    #[error("[perf_budget]: `resolution` = [{0}, {1}] has a zero side")]
    BadResolution(u32, u32),
    /// The warmup covers the whole replay, so there is nothing to judge.
    #[error("the replay has {frames} frames and the warmup leaves out {warmup}: nothing left to measure")]
    TooShort {
        /// Frames replayed.
        frames: usize,
        /// Frames the budget leaves out.
        warmup: u32,
    },
}

/// The `[perf_budget]` table of `Regia.toml` (`docs/formats/regia-toml-perf-budget.md`).
///
/// Unlike most manifest tables it refuses unknown keys: a misspelled limit would otherwise be a
/// check that never fails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerfBudget {
    /// The input recording (`.frec` or `.regiademo`), relative to the project.
    pub replay: String,
    /// Most milliseconds the 95th percentile frame may take.
    pub p95_ms: Option<f64>,
    /// Most milliseconds the 99th percentile frame may take.
    pub p99_ms: Option<f64>,
    /// Most milliseconds any frame may take.
    pub max_ms: Option<f64>,
    /// Leading frames left out of the statistics.
    pub warmup_frames: u32,
    /// Render profile preset applied for the run; `None` keeps the game's own.
    pub settings: Option<String>,
    /// Render size of a headless run.
    pub resolution: [u32; 2],
}

impl Default for PerfBudget {
    fn default() -> Self {
        Self {
            replay: String::new(),
            p95_ms: None,
            p99_ms: None,
            max_ms: None,
            warmup_frames: DEFAULT_WARMUP_FRAMES,
            settings: None,
            resolution: DEFAULT_RESOLUTION,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    perf_budget: Option<PerfBudget>,
}

impl PerfBudget {
    /// The `[perf_budget]` table of a whole `Regia.toml`; `None` when the manifest has none.
    ///
    /// # Errors
    /// [`PerfBudgetError::Parse`], or what [`PerfBudget::validate`] refuses.
    pub fn from_manifest(text: &str) -> Result<Option<Self>, PerfBudgetError> {
        let manifest: Manifest = toml::from_str(text).map_err(|e| PerfBudgetError::Parse(e.to_string()))?;
        if let Some(budget) = &manifest.perf_budget {
            budget.validate()?;
        }
        Ok(manifest.perf_budget)
    }

    /// Reads the table from the project at `root`; `None` without a manifest or without the table.
    ///
    /// # Errors
    /// [`PerfBudgetError::Io`], or the errors of [`PerfBudget::from_manifest`].
    pub fn load(root: &Path) -> Result<Option<Self>, PerfBudgetError> {
        let Some(path) = regia_core::brand::project_manifest(root) else {
            return Ok(None);
        };
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PerfBudgetError::Io(format!("{}: {e}", path.display())))?;
        Self::from_manifest(&text)
    }

    /// A budget from a JSON object with the table's keys; `replay` replaces the object's own.
    ///
    /// # Errors
    /// [`PerfBudgetError::Parse`], or what [`PerfBudget::validate`] refuses.
    pub fn from_json(value: serde_json::Value, replay: Option<&str>) -> Result<Self, PerfBudgetError> {
        let mut budget: Self =
            serde_json::from_value(value).map_err(|e| PerfBudgetError::Parse(e.to_string()))?;
        if let Some(replay) = replay {
            replay.clone_into(&mut budget.replay);
        }
        budget.validate()?;
        Ok(budget)
    }

    /// Checks the replay name, the limits and the render size.
    ///
    /// # Errors
    /// The first rule the budget breaks.
    pub fn validate(&self) -> Result<(), PerfBudgetError> {
        if self.replay.trim().is_empty() {
            return Err(PerfBudgetError::NoReplay);
        }
        let limits = self.limits();
        if limits.iter().all(|(_, limit)| limit.is_none()) {
            return Err(PerfBudgetError::NoLimit);
        }
        for (key, limit) in limits {
            if let Some(value) = limit
                && !(value.is_finite() && value > 0.0)
            {
                return Err(PerfBudgetError::BadLimit { key, value });
            }
        }
        let [width, height] = self.resolution;
        if width == 0 || height == 0 {
            return Err(PerfBudgetError::BadResolution(width, height));
        }
        Ok(())
    }

    /// The limits by key, in report order.
    #[must_use]
    pub fn limits(&self) -> [(&'static str, Option<f64>); 3] {
        [
            ("p95_ms", self.p95_ms),
            ("p99_ms", self.p99_ms),
            ("max_ms", self.max_ms),
        ]
    }
}

/// Which clock a time comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeSource {
    /// CPU time on the frame's own threads.
    Cpu,
    /// GPU timestamps.
    Gpu,
}

/// One named part of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct SpanTime {
    /// The profiling span or the GPU pass.
    pub name: &'static str,
    /// Milliseconds. CPU spans are inclusive: a parent also counts its children.
    pub ms: f64,
    /// The clock.
    pub source: TimeSource,
}

/// One replayed frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrameSample {
    /// Index of the frame in the replay, from 0.
    pub frame: u32,
    /// CPU time of the frame, without the waits for vsync, the swapchain or a frame cap.
    pub cpu_ms: f64,
    /// GPU time of the same frame; `None` when the device returned no timestamps for it.
    pub gpu_ms: Option<f64>,
    /// The most expensive parts of the frame.
    pub spans: Vec<SpanTime>,
}

impl FrameSample {
    /// The time the budget judges: the larger of the CPU and GPU times.
    #[must_use]
    pub fn work_ms(&self) -> f64 {
        self.gpu_ms.map_or(self.cpu_ms, |gpu| gpu.max(self.cpu_ms))
    }
}

/// The value at `percent` (0 to 100) of an ascending series by the nearest-rank method: the
/// smallest value with at least `percent` % of the series at or below it, which is element
/// `ceil(percent / 100 * n)` counting from 1. The rank is computed in integers, so no rounding of
/// `percent / 100` can move it. `None` for an empty series.
#[must_use]
pub fn nearest_rank(ascending: &[f64], percent: u32) -> Option<f64> {
    let rank = (ascending.len() * percent.min(100) as usize).div_ceil(100).max(1);
    ascending.get(rank - 1).copied()
}

/// Percentiles of one series of frame times.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct FrameStats {
    /// Frames in the series.
    pub frames: usize,
    /// Median.
    pub p50_ms: f64,
    /// 95th percentile.
    pub p95_ms: f64,
    /// 99th percentile.
    pub p99_ms: f64,
    /// Slowest frame.
    pub max_ms: f64,
}

impl FrameStats {
    /// The statistics of `times` in any order; `None` for an empty series.
    #[must_use]
    pub fn of(mut times: Vec<f64>) -> Option<Self> {
        times.sort_by(f64::total_cmp);
        Some(Self {
            frames: times.len(),
            p50_ms: nearest_rank(&times, 50)?,
            p95_ms: nearest_rank(&times, 95)?,
            p99_ms: nearest_rank(&times, 99)?,
            max_ms: nearest_rank(&times, 100)?,
        })
    }

    fn by_limit(&self, key: &str) -> Option<f64> {
        match key {
            "p95_ms" => Some(self.p95_ms),
            "p99_ms" => Some(self.p99_ms),
            "max_ms" => Some(self.max_ms),
            _ => None,
        }
    }
}

/// A limit the run went over.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Exceeded {
    /// The budget key (`p95_ms`, `p99_ms` or `max_ms`).
    pub limit: &'static str,
    /// The budget.
    pub budget_ms: f64,
    /// What the run measured.
    pub measured_ms: f64,
}

/// One of the slowest frames.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorstFrame {
    /// Index of the frame in the replay, from 0.
    pub frame: u32,
    /// The judged time ([`FrameSample::work_ms`]).
    pub work_ms: f64,
    /// CPU time.
    pub cpu_ms: f64,
    /// GPU time, when sampled.
    pub gpu_ms: Option<f64>,
    /// The most expensive parts.
    pub spans: Vec<SpanTime>,
}

/// What the run measured on, filled in by the host.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct RunInfo {
    /// The GPU; `None` for a run without a device.
    pub adapter: Option<String>,
    /// The graphics API of that GPU.
    pub backend: Option<String>,
    /// `debug` or `release`, from the build's debug assertions.
    pub build: &'static str,
    /// Whether the views were drawn without a window.
    pub headless: bool,
    /// Render size; `None` when nothing was drawn.
    pub resolution: Option<[u32; 2]>,
    /// The recording's fixed steps per second.
    pub tick_rate_hz: f64,
    /// Whether the replay's state hashes were compared. `false` for a recording that holds input
    /// alone.
    pub hashes_checked: bool,
}

/// The result of a run, as `play.replay_budget` answers and `cargo xtask replay-budget` writes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetReport {
    /// [`REPORT_FORMAT`].
    pub format: &'static str,
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// `true` when no limit was exceeded.
    pub passed: bool,
    /// The limits that were, in the order p95, p99, max.
    pub exceeded: Vec<Exceeded>,
    /// The budget the run was judged by.
    pub budget: PerfBudget,
    /// Frames replayed, warmup included.
    pub replayed_frames: usize,
    /// Statistics of the judged time.
    pub work: FrameStats,
    /// Statistics of the CPU time.
    pub cpu: FrameStats,
    /// Statistics of the GPU time over the frames that have one; `None` without GPU timestamps.
    pub gpu: Option<FrameStats>,
    /// The slowest frames, slowest first; equal times in replay order.
    pub worst: Vec<WorstFrame>,
    /// What the run measured on.
    pub run: RunInfo,
}

/// Judges `samples` (in replay order) by `budget`: leaves out the first
/// [`PerfBudget::warmup_frames`], computes the statistics of the rest and compares them with the
/// limits. A limit is exceeded only by a larger time; meeting it exactly passes.
///
/// # Errors
/// [`PerfBudgetError::TooShort`] when the warmup leaves no frame.
pub fn evaluate(
    budget: &PerfBudget,
    samples: &[FrameSample],
    run: RunInfo,
) -> Result<BudgetReport, PerfBudgetError> {
    let measured = samples.get(budget.warmup_frames as usize..).unwrap_or_default();
    let too_short = PerfBudgetError::TooShort {
        frames: samples.len(),
        warmup: budget.warmup_frames,
    };
    let stats = |time: fn(&FrameSample) -> f64| FrameStats::of(measured.iter().map(time).collect());
    let (Some(work), Some(cpu)) = (stats(FrameSample::work_ms), stats(|s| s.cpu_ms)) else {
        return Err(too_short);
    };
    let gpu = FrameStats::of(measured.iter().filter_map(|s| s.gpu_ms).collect());

    let exceeded: Vec<Exceeded> = budget
        .limits()
        .into_iter()
        .filter_map(|(limit, budget_ms)| {
            let (budget_ms, measured_ms) = (budget_ms?, work.by_limit(limit)?);
            (measured_ms > budget_ms).then_some(Exceeded {
                limit,
                budget_ms,
                measured_ms,
            })
        })
        .collect();

    let mut slowest: Vec<&FrameSample> = measured.iter().collect();
    slowest.sort_by(|a, b| {
        b.work_ms()
            .total_cmp(&a.work_ms())
            .then_with(|| a.frame.cmp(&b.frame))
    });
    let worst = slowest
        .into_iter()
        .take(WORST_FRAMES)
        .map(|s| WorstFrame {
            frame: s.frame,
            work_ms: s.work_ms(),
            cpu_ms: s.cpu_ms,
            gpu_ms: s.gpu_ms,
            spans: s.spans.clone(),
        })
        .collect();

    Ok(BudgetReport {
        format: REPORT_FORMAT,
        version: REPORT_VERSION,
        passed: exceeded.is_empty(),
        exceeded,
        budget: budget.clone(),
        replayed_frames: samples.len(),
        work,
        cpu,
        gpu,
        worst,
        run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_series(times: &[f64]) -> Vec<FrameSample> {
        times
            .iter()
            .zip(0u32..)
            .map(|(&cpu_ms, frame)| FrameSample {
                frame,
                cpu_ms,
                ..FrameSample::default()
            })
            .collect()
    }

    fn budget(p95_ms: f64, warmup_frames: u32) -> PerfBudget {
        PerfBudget {
            replay: "a.frec".into(),
            p95_ms: Some(p95_ms),
            warmup_frames,
            ..PerfBudget::default()
        }
    }

    fn judge(budget: &PerfBudget, samples: &[FrameSample]) -> BudgetReport {
        evaluate(budget, samples, RunInfo::default()).expect("enough frames")
    }

    /// Worked examples of the nearest-rank method, then the ranks of 1..=200.
    #[test]
    fn percentiles_match_reference() {
        let five = [15.0, 20.0, 35.0, 40.0, 50.0];
        for (percent, expected) in [(5, 15.0), (30, 20.0), (40, 20.0), (50, 35.0), (100, 50.0)] {
            assert_eq!(nearest_rank(&five, percent), Some(expected), "p{percent}");
        }
        let ten = [3.0, 6.0, 7.0, 8.0, 8.0, 10.0, 13.0, 15.0, 16.0, 20.0];
        for (percent, expected) in [(25, 7.0), (50, 8.0), (75, 15.0), (100, 20.0)] {
            assert_eq!(nearest_rank(&ten, percent), Some(expected), "p{percent}");
        }
        assert_eq!(nearest_rank(&[], 50), None);
        assert_eq!(nearest_rank(&[4.0], 0), Some(4.0));

        // Unsorted on purpose: 200, 199, .., 1.
        let stats = FrameStats::of((1..=200).rev().map(f64::from).collect()).expect("not empty");
        assert_eq!(
            stats,
            FrameStats {
                frames: 200,
                p50_ms: 100.0,
                p95_ms: 190.0,
                p99_ms: 198.0,
                max_ms: 200.0,
            }
        );
    }

    #[test]
    fn warmup_frames_excluded() {
        let mut times = vec![500.0; 3];
        times.extend([10.0; 20]);
        let report = judge(&budget(16.6, 3), &cpu_series(&times));
        assert_eq!(report.replayed_frames, 23);
        assert_eq!(report.work.frames, 20);
        assert_eq!(report.work.max_ms, 10.0);
        assert!(report.passed);
        assert!(report.worst.iter().all(|w| w.frame >= 3), "{:?}", report.worst);

        let all_warmup = evaluate(&budget(16.6, 23), &cpu_series(&times), RunInfo::default());
        assert_eq!(
            all_warmup,
            Err(PerfBudgetError::TooShort {
                frames: 23,
                warmup: 23
            })
        );
    }

    #[test]
    fn verdict_fails_on_p95_over_budget() {
        // 10 of 100 frames are slow: p95 is a slow frame, the median is not.
        let mut times = vec![10.0; 90];
        times.extend([20.0; 10]);
        let report = judge(&budget(16.6, 0), &cpu_series(&times));
        assert!(!report.passed);
        assert_eq!(report.work.p50_ms, 10.0);
        assert_eq!(
            report.exceeded,
            [Exceeded {
                limit: "p95_ms",
                budget_ms: 16.6,
                measured_ms: 20.0
            }]
        );
    }

    #[test]
    fn verdict_passes_under_budget() {
        // 4 of 100 frames are slow: p95 is a fast frame, p99 and max sit exactly on their limits.
        let mut times = vec![10.0; 96];
        times.extend([20.0; 4]);
        let limits = PerfBudget {
            p99_ms: Some(20.0),
            max_ms: Some(20.0),
            ..budget(16.6, 0)
        };
        let report = judge(&limits, &cpu_series(&times));
        assert!(report.passed, "{:?}", report.exceeded);
        assert_eq!(report.work.p95_ms, 10.0);
        assert_eq!(report.work.max_ms, 20.0);
    }

    #[test]
    fn worst_frames_reported_in_order() {
        let mut samples = cpu_series(&[9.0, 30.0, 8.0, 12.0, 30.0, 7.0, 11.0, 10.0]);
        samples[6].gpu_ms = Some(40.0);
        samples[6].spans = vec![SpanTime {
            name: "opaque",
            ms: 25.0,
            source: TimeSource::Gpu,
        }];
        let report = judge(&budget(100.0, 0), &samples);
        let order: Vec<(u32, f64)> = report.worst.iter().map(|w| (w.frame, w.work_ms)).collect();
        assert_eq!(order, [(6, 40.0), (1, 30.0), (4, 30.0), (3, 12.0), (7, 10.0)]);
        assert_eq!(report.worst[0].spans[0].name, "opaque");
    }

    #[test]
    fn a_frame_costs_the_larger_of_its_cpu_and_gpu_times() {
        let mut samples = cpu_series(&[5.0, 30.0, 5.0]);
        samples[0].gpu_ms = Some(12.0);
        samples[1].gpu_ms = Some(12.0);
        let report = judge(&budget(100.0, 0), &samples);
        assert_eq!(report.work.max_ms, 30.0);
        assert_eq!(report.work.p50_ms, 12.0);
        assert_eq!(report.gpu.map(|g| (g.frames, g.max_ms)), Some((2, 12.0)));
        assert_eq!(judge(&budget(100.0, 0), &cpu_series(&[1.0])).gpu, None);
    }

    #[test]
    fn manifest_table_reads_and_refuses() {
        let read = |table: &str| PerfBudget::from_manifest(&format!("[project]\nname = \"a\"\n{table}"));
        assert_eq!(read(""), Ok(None));
        let full = read(
            "[perf_budget]\nreplay = \"a.frec\"\np95_ms = 16.6\np99_ms = 25\nmax_ms = 50\nsettings = \"Medium\"",
        )
        .expect("valid")
        .expect("present");
        assert_eq!(full.p99_ms, Some(25.0));
        assert_eq!(full.warmup_frames, DEFAULT_WARMUP_FRAMES);
        assert_eq!(full.resolution, DEFAULT_RESOLUTION);
        assert_eq!(full.settings.as_deref(), Some("Medium"));

        assert_eq!(read("[perf_budget]\np95_ms = 9"), Err(PerfBudgetError::NoReplay));
        assert_eq!(
            read("[perf_budget]\nreplay = \"a.frec\""),
            Err(PerfBudgetError::NoLimit)
        );
        assert_eq!(
            read("[perf_budget]\nreplay = \"a.frec\"\nmax_ms = 0"),
            Err(PerfBudgetError::BadLimit {
                key: "max_ms",
                value: 0.0
            })
        );
        assert!(matches!(
            read("[perf_budget]\nreplay = \"a.frec\"\nmax_ms = nan"),
            Err(PerfBudgetError::BadLimit { .. })
        ));
        // A misspelled limit is an error, not a limit that never applies.
        let misspelled = read("[perf_budget]\nreplay = \"a.frec\"\nmax_ms = 50\np95 = 16.6");
        assert!(
            matches!(misspelled, Err(PerfBudgetError::Parse(_))),
            "{misspelled:?}"
        );
        assert!(matches!(
            read("[perf_budget]\nreplay = \"a.frec\"\nmax_ms = \"fast\""),
            Err(PerfBudgetError::Parse(_))
        ));
    }
}
