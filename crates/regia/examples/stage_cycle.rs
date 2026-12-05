// SPDX-License-Identifier: MPL-2.0
//! Stage cycles in one window (ADR-11184): `regia::run_stages` alternates two stages, each with
//! its own camera, cube and clear color (grey during the request's loading frame), `--cycles`
//! times (default 50), after a fixed warm-up that fills the process profiler's bounded frame
//! history, with a lifecycle drill
//! (suspend -> resume, the Android home-press path) right after every odd change and right
//! before every even one. After each change it samples the stage runner's window facts, the
//! process's resident memory and the GPU allocator, and at the end prints one JSON line and exits
//! 0 when:
//!
//! - the runner created one OS window for the whole run, and its id never changed;
//! - the GPU allocator's bytes after the last change are within 1 MiB of those after the tenth
//!   (where the backend reports them: Vulkan and D3D12);
//! - the leak measure's slope from the tenth change to the last is under 256 KiB per change (two
//!   samples differ by tens of megabytes on their own, so the trend is the bar). The measure is
//!   resident memory, except on Windows, where it is the private commit, and on macOS and iOS,
//!   where it is the physical footprint (ADR-12340): the working set grows and is trimmed at the
//!   OS's discretion, so it can hide growth or show some that is not a leak, while committed memory
//!   counts whether or not it is resident; Apple's footprint also counts the GPU and IOSurface
//!   memory charged to the process, which resident memory leaves out. The slope is least squares,
//!   except for the footprint, where it is the median of the Theil-Sen slopes (median pairwise
//!   slopes) of consecutive blocks of at least 50 changes (ADR-12424): the footprint jumps by
//!   100-150 MB at some samples and not others (drawable memory released asynchronously after a
//!   surface recreation), which swings a least-squares slope by about 1 MB per change between runs
//!   of the same build, and its graphics ledger can grow once by hundreds of megabytes and stay
//!   there. The medians ignore the jumps and the one-time step and still read a per-change leak,
//!   which raises every block, at its full size;
//! - the window, created hidden (`WindowReveal::AfterFirstFrame`), was visible (`Some(true)`) at
//!   every sample when the platform reports visibility (X11, Windows, macOS);
//! - every stage presented a frame into the window before its sample, and surface acquires that
//!   timed out or were refused as occluded are under half of the run's frames (ADR-11635): on
//!   Wayland, which reports no visibility, the presents are the proof a frame reached the screen.
//!
//! ```text
//! cargo run -p regia --example stage_cycle -- --cycles 50
//! xvfb-run -a cargo run -p regia --example stage_cycle        # Linux without a desktop (lavapipe)
//! cargo run -p regia --example stage_cycle -- --cycles 300    # Windows, macOS, iOS
//! ```
//!
//! On Windows private commit warms up until about change 100 before it levels off, so fifty
//! changes leave the warm-up inside the slope window; 300 changes measure the level trend with the
//! same baseline and limit (ADR-12340). On macOS and iOS the footprint's parts move in bounded
//! steps larger than fifty changes' whole allowance (256 KiB x 40 = 10 MiB): the graphics ledger
//! holds one to four ~28 MB drawables depending on what the compositor still retains, and native
//! (non-Rust) CPU memory rises in ~7 MB steps while the machine is under load. Over fifty changes
//! a step or a shift in the mix of drawable levels reads as a trend; 300 changes make five blocks of
//! 58, and a step or a shifted mix inside one or two of them leaves the median of the block slopes on
//! the underlying trend (ADR-12424).

use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use regia::app::stage::{CurrentStage, PendingStage, RequestStage, StageRunnerStats};
use regia::platform::LifecycleDrill;
use regia::prelude::*;
use regia::render::primitives::{Primitive, PrimitiveShape};
use regia::render::{Camera, LiveGpuObjects, RenderDevice};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Frames each stage runs before it asks for the next one.
const FRAMES_PER_STAGE: u32 = 5;
/// Fill the process profiler's bounded history before measuring any stage change.
const WARMUP_FRAMES: u32 = regia::core::profiling::HISTORY_FRAMES as u32;
/// The change from which growth is measured (the first ones fill caches).
const BASELINE_CHANGE: usize = 10;
/// GPU bytes the last change may be above the baseline.
const GPU_SLACK_BYTES: i64 = 1 << 20;
/// Bytes per change the leak measure may grow by after the baseline.
const RSS_SLACK_PER_CHANGE: i64 = 256 << 10;

/// One sample, taken on a stage's third measured frame (after the initial history warm-up).
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    change: u64,
    windows_created: u32,
    window_id: Option<u64>,
    rss: Option<u64>,
    /// Private commit, where the platform reports it (Windows; ADR-12340).
    commit: Option<u64>,
    /// Physical footprint, where the platform reports it (macOS, iOS; ADR-12340).
    footprint: Option<u64>,
    /// The parts of the footprint, where the platform reports them (macOS, iOS; ADR-12424).
    vm: Option<regia::platform::VmAccounting>,
    /// Requested live bytes tracked by Rust's global allocator (excludes native driver heaps).
    heap: i64,
    profiler_frames: usize,
    profiler_shards: usize,
    profiler_systems: usize,
    profiler_hosts: usize,
    gpu_objects: Option<usize>,
    gpu_bytes: Option<u64>,
    /// The OS window's visibility, where the platform reports it (not Wayland or mobile).
    visible: Option<bool>,
    /// This stage's world presented a frame into the primary window before the sample.
    presented: bool,
}

/// Outlives every stage's world.
static SAMPLES: Mutex<Vec<Sample>> = Mutex::new(Vec::new());
/// A completed successful verdict is required even if the runner exits cleanly.
static ACCEPTED: AtomicBool = AtomicBool::new(false);
/// App frames run in the whole process (every stage), the denominator of the acquire bar.
static FRAMES: AtomicU64 = AtomicU64::new(0);

#[derive(Resource, Clone, Copy)]
struct Cycles(u64);

fn stage(name: &str, app: &mut App, cycles: u64) {
    let color = if name == "red" {
        [0.6, 0.15, 0.1, 1.0]
    } else {
        [0.1, 0.2, 0.6, 1.0]
    };
    app.insert_resource(ClearColor(color))
        .insert_resource(Cycles(cycles))
        // Created hidden, shown once its first frame drew (read when the window is created).
        .insert_resource(regia::platform::WindowReveal::AfterFirstFrame)
        .add_systems(Startup, spawn_scene)
        .add_systems(Update, (drive, loading_screen));
}

/// The loading screen: while a request waits for its change, the stage clears to grey. That frame
/// stays on screen while the next stage builds.
fn loading_screen(pending: Res<PendingStage>, mut clear: ResMut<ClearColor>) {
    if pending.next().is_some() {
        clear.0 = [0.3, 0.3, 0.3, 1.0];
    }
}

fn spawn_scene(mut commands: Commands) {
    commands.spawn((
        Camera::default(),
        regia_scene::Transform::from_translation(regia::core::math::Vec3::new(0.0, 0.0, 4.0)),
    ));
    commands.spawn((
        Primitive::new(PrimitiveShape::default()),
        regia_scene::Transform::default(),
    ));
}

/// What a sample reads: the runner's stage facts, the GPU device and the OS window.
type Facts<'w> = (
    Option<Res<'w, StageRunnerStats>>,
    Option<Res<'w, RenderDevice>>,
    Option<Res<'w, regia::platform::WindowHandles>>,
    Option<Res<'w, regia::platform::PrimaryWindowPresented>>,
);

fn drive(
    mut frame: Local<u32>,
    stage: Res<CurrentStage>,
    cycles: Res<Cycles>,
    (stats, device, handles, presented): Facts<'_>,
    mut drill: Option<ResMut<LifecycleDrill>>,
    mut next: MessageWriter<RequestStage>,
    mut exit: MessageWriter<AppExit>,
) {
    *frame += 1;
    FRAMES.fetch_add(1, Ordering::Relaxed);
    let stage_frame = if stage.changes == 0 {
        frame.saturating_sub(WARMUP_FRAMES)
    } else {
        *frame
    };
    if stage_frame == 0 {
        return;
    }
    let odd = stage.changes % 2 == 1;
    match stage_frame {
        // A suspend -> resume of the surface this stage was handed (runs at the next frame's start).
        1 if odd => {
            if let Some(drill) = drill.as_deref_mut() {
                let _ = drill.request(1);
            }
        }
        3 => {
            if (stage.changes == BASELINE_CHANGE as u64 || stage.changes == cycles.0)
                && let Some(report) = device.as_ref().and_then(|d| d.instance.generate_report())
            {
                eprintln!(
                    "stage_cycle GPU registry at change {}: {report:#?}",
                    stage.changes
                );
            }
            let sample = Sample {
                change: stage.changes,
                windows_created: stats.as_ref().map_or(0, |s| s.windows_created),
                window_id: stats.as_ref().and_then(|s| s.window_id),
                rss: regia::platform::process_memory().map(|m| m.resident_bytes),
                commit: regia::platform::private_commit_bytes(),
                footprint: regia::platform::memory_footprint().map(|f| f.footprint_bytes),
                vm: regia::platform::vm_accounting(),
                heap: alloc_counter::process_live_bytes(),
                profiler_frames: regia::frame_profiler().frame_count(),
                profiler_shards: regia::frame_profiler().shard_count(),
                profiler_systems: regia::core::profiling::system_count(),
                profiler_hosts: regia::core::profiling::host_span_count(),
                gpu_objects: device
                    .as_ref()
                    .and_then(|d| LiveGpuObjects::of(&d.instance))
                    .map(|objects| objects.total()),
                gpu_bytes: device
                    .as_ref()
                    .and_then(|d| d.device.generate_allocator_report())
                    .map(|r| r.total_allocated_bytes),
                visible: handles
                    .as_ref()
                    .and_then(|h| h.iter().next().and_then(|(_, w)| w.is_visible())),
                presented: presented.as_ref().is_some_and(|p| p.is_presented()),
            };
            SAMPLES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(sample);
            // A suspend -> resume right before the change of the next frame.
            if !odd && let Some(drill) = drill.as_deref_mut() {
                let _ = drill.request(1);
            }
        }
        FRAMES_PER_STAGE => {
            if stage.changes >= cycles.0 {
                let pass = report(cycles.0);
                ACCEPTED.store(pass, Ordering::Relaxed);
                exit.write(if pass {
                    AppExit::Success
                } else {
                    AppExit::Error(std::num::NonZeroU8::MIN)
                });
            } else {
                let to = if stage.name == "red" { "blue" } else { "red" };
                next.write(RequestStage::new(to));
            }
        }
        _ => {}
    }
}

/// Prints the JSON verdict; `true` when every check passed.
fn report(cycles: u64) -> bool {
    let samples = SAMPLES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let one_window = samples.iter().all(|s| s.windows_created == 1);
    let first_id = samples.first().and_then(|s| s.window_id);
    let same_window = first_id.is_some() && samples.iter().all(|s| s.window_id == first_id);
    let base = samples.get(BASELINE_CHANGE).copied().unwrap_or_default();
    let last = samples.last().copied().unwrap_or_default();
    let gpu_growth = match (base.gpu_bytes, last.gpu_bytes) {
        (Some(a), Some(b)) => Some(b as i64 - a as i64),
        _ => None,
    };
    let rss_growth = match (base.rss, last.rss) {
        (Some(a), Some(b)) => Some(b as i64 - a as i64),
        _ => None,
    };
    let heap_growth = last.heap - base.heap;
    let rss_slope = slope_after_baseline(&samples, |s| s.rss);
    let rss_flat = within_slack(rss_slope);
    let leak = leak_bar(&samples);
    let gpu_flat = gpu_growth.is_none_or(|g| g <= GPU_SLACK_BYTES);
    let enough = samples.len() as u64 > cycles.min(BASELINE_CHANGE as u64);
    let frames = FRAMES.load(Ordering::Relaxed);
    // Timeouts and occluded refusals (`SurfaceOther` also counts the rare validation error).
    let failed_acquires = regia::core::telemetry::counter(regia::core::telemetry::Counter::SurfaceTimeout)
        + regia::core::telemetry::counter(regia::core::telemetry::Counter::SurfaceOther);
    let screen = on_screen(&samples, frames, failed_acquires);
    let shown = screen.pass();
    let profiler_warm = samples
        .iter()
        .all(|s| s.profiler_frames == regia::core::profiling::HISTORY_FRAMES);
    let profiling_enabled = regia::frame_profiler().is_enabled();
    let tracing_enabled = tracing::enabled!(tracing::Level::INFO) || tracing::enabled!(tracing::Level::TRACE);
    let pass = one_window
        && same_window
        && gpu_flat
        && leak.flat
        && enough
        && shown
        && profiler_warm
        && profiling_enabled;
    let gpu: Vec<String> = samples
        .iter()
        .map(|s| s.gpu_bytes.map_or("null".into(), |b| b.to_string()))
        .collect();
    let rss: Vec<String> = samples
        .iter()
        .map(|s| s.rss.map_or("null".into(), |b| b.to_string()))
        .collect();
    let commit: Vec<String> = samples
        .iter()
        .map(|s| s.commit.map_or("null".into(), |b| b.to_string()))
        .collect();
    let footprint: Vec<String> = samples
        .iter()
        .map(|s| s.footprint.map_or("null".into(), |b| b.to_string()))
        .collect();
    let heap: Vec<String> = samples.iter().map(|s| s.heap.to_string()).collect();
    let (gpu, rss, commit, footprint, heap) = (
        gpu.join(","),
        rss.join(","),
        commit.join(","),
        footprint.join(","),
        heap.join(","),
    );
    let vm = vm_arrays(&samples);
    let LeakBar {
        measure: leak_measure,
        flat: leak_flat,
        ..
    } = leak;
    let leak_estimator = leak_measure.estimator().name();
    let leak_measure = leak_measure.name();
    let leak_slope = leak.slope.map_or("null".into(), |b| format!("{b:.0}"));
    let leak_ols_slope = leak.least_squares.map_or("null".into(), |b| format!("{b:.0}"));
    let OnScreen {
        visibility_reported,
        stages_presented,
        acquires_dominated,
        ..
    } = screen;
    let gpu_measured = gpu_growth.is_some();
    // Named captures for every field after the positional block: positional arguments here once
    // drifted out of order and labelled the byte arrays as the on-screen fields.
    println!(
        "{{\"stage_cycle\":{{\"cycles\":{cycles},\"warmup_frames\":{WARMUP_FRAMES},\"profiler_warm\":{profiler_warm},\"profiler_frames\":{},\"profiler_shards\":{},\"samples\":{},\"one_window\":{one_window},\"same_window\":{same_window},\
         \"window_id\":{},\"gpu_growth_bytes\":{},\"rss_growth_bytes\":{},\"rss_slope_bytes_per_change\":{},\"gpu_flat\":{gpu_flat},\"rss_flat\":{rss_flat},\"shown\":{shown},\
         \"profiling_enabled\":{profiling_enabled},\"tracing_enabled\":{tracing_enabled},\"profiler_systems_baseline\":{},\"profiler_systems_last\":{},\"profiler_hosts_baseline\":{},\"profiler_hosts_last\":{},\"gpu_objects_baseline\":{},\"gpu_objects_last\":{},\
         \"visibility_reported\":{visibility_reported},\"stages_presented\":{stages_presented},\"frames\":{frames},\"failed_acquires\":{failed_acquires},\"acquires_dominated\":{acquires_dominated},\"gpu_measured\":{gpu_measured},\
         \"leak_measure\":\"{leak_measure}\",\"leak_estimator\":\"{leak_estimator}\",\"leak_slope_bytes_per_change\":{leak_slope},\"leak_least_squares_bytes_per_change\":{leak_ols_slope},\"leak_flat\":{leak_flat},{vm}\
         \"heap_growth_bytes\":{heap_growth},\"heap_bytes\":[{heap}],\"gpu_bytes\":[{gpu}],\"rss_bytes\":[{rss}],\"commit_bytes\":[{commit}],\"footprint_bytes\":[{footprint}],\"pass\":{pass}}}}}",
        last.profiler_frames,
        last.profiler_shards,
        samples.len(),
        first_id.map_or("null".into(), |id| id.to_string()),
        gpu_growth.map_or("null".into(), |g| g.to_string()),
        rss_growth.map_or("null".into(), |g| g.to_string()),
        rss_slope.map_or("null".into(), |b| format!("{b:.0}")),
        base.profiler_systems,
        last.profiler_systems,
        base.profiler_hosts,
        last.profiler_hosts,
        base.gpu_objects.map_or("null".into(), |n| n.to_string()),
        last.gpu_objects.map_or("null".into(), |n| n.to_string()),
    );
    pass
}

/// What the leak bar reads (ADR-12340).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeakMeasure {
    /// `ProcessMemory::resident_bytes` (Linux, Android; Windows, macOS and iOS when their measure
    /// is missing).
    Resident,
    /// `private_commit_bytes` (Windows).
    PrivateCommit,
    /// `MemoryFootprint::footprint_bytes` (macOS, iOS).
    Footprint,
}

impl LeakMeasure {
    /// The verdict's `leak_measure` value.
    fn name(self) -> &'static str {
        match self {
            Self::Resident => "resident",
            Self::PrivateCommit => "private_commit",
            Self::Footprint => "phys_footprint",
        }
    }

    /// How the bar reads this measure's trend (ADR-12424).
    fn estimator(self) -> SlopeEstimator {
        match self {
            Self::Resident | Self::PrivateCommit => SlopeEstimator::LeastSquares,
            Self::Footprint => SlopeEstimator::BlockTheilSen,
        }
    }
}

/// How a bar reads a trend from samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlopeEstimator {
    /// The least-squares slope ([`slope`]).
    LeastSquares,
    /// The median of the Theil-Sen slopes of consecutive blocks of changes ([`block_median_slope`]).
    BlockTheilSen,
}

impl SlopeEstimator {
    /// The verdict's `leak_estimator` value.
    fn name(self) -> &'static str {
        match self {
            Self::LeastSquares => "least_squares",
            Self::BlockTheilSen => "block_theil_sen",
        }
    }

    fn slope(self, points: &[(f64, f64)]) -> Option<f64> {
        match self {
            Self::LeastSquares => slope(points),
            Self::BlockTheilSen => block_median_slope(points),
        }
    }
}

/// The leak bar: which measure, its slope from the baseline on (by the measure's estimator), the
/// least-squares slope for comparison, and whether the slope is within the slack.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LeakBar {
    measure: LeakMeasure,
    slope: Option<f64>,
    least_squares: Option<f64>,
    flat: bool,
}

/// Private commit when every sample from the baseline on has it (only Windows reports it), else the
/// physical footprint on the same terms (only macOS and iOS report it), else resident memory: a
/// failed query falls back to resident memory rather than to no bar.
fn leak_bar(samples: &[Sample]) -> LeakBar {
    let everywhere = |bytes: fn(&Sample) -> Option<u64>| {
        samples
            .get(BASELINE_CHANGE..)
            .is_some_and(|measured| !measured.is_empty() && measured.iter().all(|s| bytes(s).is_some()))
    };
    let commit: fn(&Sample) -> Option<u64> = |s| s.commit;
    let footprint: fn(&Sample) -> Option<u64> = |s| s.footprint;
    let rss: fn(&Sample) -> Option<u64> = |s| s.rss;
    let (measure, bytes) = if everywhere(commit) {
        (LeakMeasure::PrivateCommit, commit)
    } else if everywhere(footprint) {
        (LeakMeasure::Footprint, footprint)
    } else {
        (LeakMeasure::Resident, rss)
    };
    let points = points_after_baseline(samples, bytes);
    let slope = measure.estimator().slope(&points);
    LeakBar {
        measure,
        slope,
        least_squares: self::slope(&points),
        flat: within_slack(slope),
    }
}

/// Memory moves by tens of megabytes between two samples (the allocator's arenas, a software
/// adapter's memory, background pipeline compiles), so a bar reads its trend: the least-squares
/// slope of `bytes` over the changes from the baseline on.
fn slope_after_baseline(samples: &[Sample], bytes: impl Fn(&Sample) -> Option<u64>) -> Option<f64> {
    slope(&points_after_baseline(samples, bytes))
}

/// `(change, bytes)` for every sample from the baseline on that has a figure.
fn points_after_baseline(samples: &[Sample], bytes: impl Fn(&Sample) -> Option<u64>) -> Vec<(f64, f64)> {
    samples
        .iter()
        .skip(BASELINE_CHANGE)
        .filter_map(|s| bytes(s).map(|b| (s.change as f64, b as f64)))
        .collect()
}

/// Reads one part of the footprint from a sample's [`regia::platform::VmAccounting`].
type VmPart = fn(&regia::platform::VmAccounting) -> Option<u64>;

/// The per-sample parts of the footprint as JSON members (`"vm_<part>_bytes":[...],`), one array per
/// [`regia::platform::VmAccounting`] field the footprint is made of; empty where no sample has them.
fn vm_arrays(samples: &[Sample]) -> String {
    if samples.iter().all(|s| s.vm.is_none()) {
        return String::new();
    }
    let parts: [(&str, VmPart); 8] = [
        ("internal", |v| Some(v.internal)),
        ("compressed", |v| Some(v.compressed)),
        ("purgeable_volatile", |v| Some(v.purgeable_volatile_pmap)),
        ("purgeable_nonvolatile", |v| v.purgeable_nonvolatile),
        ("graphics_footprint", |v| v.graphics_footprint),
        ("graphics_compressed", |v| v.graphics_footprint_compressed),
        ("media_footprint", |v| v.media_footprint),
        ("footprint_peak", |v| v.footprint_peak),
    ];
    let mut out = String::new();
    for (name, part) in parts {
        let values: Vec<String> = samples
            .iter()
            .map(|s| {
                s.vm.as_ref()
                    .and_then(part)
                    .map_or("null".into(), |b| b.to_string())
            })
            .collect();
        out.push_str(&format!("\"vm_{name}_bytes\":[{}],", values.join(",")));
    }
    out
}

/// A slope at or under [`RSS_SLACK_PER_CHANGE`]; no slope (no figures) does not fail.
fn within_slack(slope: Option<f64>) -> bool {
    slope.is_none_or(|per_change| per_change <= RSS_SLACK_PER_CHANGE as f64)
}

/// Whether frames reached the screen (ADR-11635): `shown` in the verdict is [`OnScreen::pass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OnScreen {
    /// Some sample's platform reported visibility (then every sample must be `Some(true)`).
    visibility_reported: bool,
    /// Every reported visibility was `Some(true)`.
    visible: bool,
    /// Stages whose sample saw a primary-window present.
    stages_presented: usize,
    /// Every stage presented, and there was at least one sample.
    all_presented: bool,
    /// Timed-out or occluded acquires are at least half of the run's frames.
    acquires_dominated: bool,
}

impl OnScreen {
    fn pass(self) -> bool {
        self.visible && self.all_presented && !self.acquires_dominated
    }
}

/// [`OnScreen`] of a run's samples, its frame count and its failed surface acquires. A platform
/// that reports visibility at one sample and not at another fails, since the window's state is
/// then unknown at that sample.
fn on_screen(samples: &[Sample], frames: u64, failed_acquires: u64) -> OnScreen {
    let visibility_reported = samples.iter().any(|s| s.visible.is_some());
    let visible = !visibility_reported || samples.iter().all(|s| s.visible == Some(true));
    let stages_presented = samples.iter().filter(|s| s.presented).count();
    OnScreen {
        visibility_reported,
        visible,
        stages_presented,
        all_presented: !samples.is_empty() && stages_presented == samples.len(),
        acquires_dominated: failed_acquires.saturating_mul(2) >= frames,
    }
}

/// Changes per block of [`block_median_slope`]: a fifty-change run is one block.
const BLOCK_POINTS: usize = 50;

/// The median of the [`median_slope`]s of `points` split into an odd number of consecutive blocks of
/// at least [`BLOCK_POINTS`] points (one block, plain Theil-Sen, below twice that). A per-change leak
/// raises every block's slope, while a one-time step (a driver pool that grows once by hundreds of
/// megabytes) raises only the block it lands in, which the median of three or more blocks ignores.
fn block_median_slope(points: &[(f64, f64)]) -> Option<f64> {
    let mut blocks = (points.len() / BLOCK_POINTS).max(1);
    if blocks.is_multiple_of(2) {
        blocks -= 1;
    }
    let mut slopes: Vec<f64> = (0..blocks)
        .filter_map(|b| median_slope(&points[b * points.len() / blocks..(b + 1) * points.len() / blocks]))
        .collect();
    if slopes.is_empty() {
        return None;
    }
    slopes.sort_unstable_by(f64::total_cmp);
    Some(slopes[slopes.len() / 2])
}

/// The Theil-Sen slope of `points`: the median of the slopes between every pair with distinct x
/// (`None` when there is no such pair). Up to about 29 % of the points can sit anywhere without
/// moving it, where one far point moves a least-squares slope (Sen 1968).
fn median_slope(points: &[(f64, f64)]) -> Option<f64> {
    let mut slopes: Vec<f64> = points
        .iter()
        .enumerate()
        .flat_map(|(i, &(x0, y0))| {
            points[i + 1..].iter().filter_map(move |&(x1, y1)| {
                let dx = x1 - x0;
                (dx.abs() > 0.0).then(|| (y1 - y0) / dx)
            })
        })
        .collect();
    if slopes.is_empty() {
        return None;
    }
    slopes.sort_unstable_by(f64::total_cmp);
    let mid = slopes.len() / 2;
    Some(if slopes.len().is_multiple_of(2) {
        (slopes[mid - 1] + slopes[mid]) / 2.0
    } else {
        slopes[mid]
    })
}

/// The least-squares slope of `points` (`None` for fewer than two distinct x).
fn slope(points: &[(f64, f64)]) -> Option<f64> {
    let n = points.len() as f64;
    let (mx, my) = points
        .iter()
        .fold((0.0, 0.0), |(x, y), (px, py)| (x + px / n, y + py / n));
    let (num, den) = points.iter().fold((0.0, 0.0), |(num, den), (x, y)| {
        (num + (x - mx) * (y - my), den + (x - mx) * (x - mx))
    });
    (den > 0.0).then_some(num / den)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    // Negative control for retention diagnosis. It can never yield an acceptance pass:
    // `report` requires profiling_enabled as well as the unchanged memory/window checks.
    let no_tracing = args.iter().any(|arg| arg == "--diagnostic-no-tracing");
    if no_tracing || args.iter().any(|arg| arg == "--diagnostic-no-profiler") {
        regia::frame_profiler().set_enabled(false);
    }
    let _diagnostic_log = if no_tracing {
        match regia::core::log::init(regia::core::log::LogConfig {
            filter: "off".into(),
            profiler: None,
            ..Default::default()
        }) {
            Ok(guard) => Some(guard),
            Err(err) => {
                eprintln!("stage_cycle: diagnostic logger: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let cycles = match args.iter().position(|a| a == "--cycles") {
        None => 50,
        Some(i) => match args.get(i + 1).and_then(|v| v.parse::<u64>().ok()) {
            Some(n) if n > 0 => n,
            _ => {
                eprintln!("stage_cycle: --cycles needs a positive number");
                return ExitCode::from(2);
            }
        },
    };
    let exit = regia::run_stages("red", move |name, app| stage(name, app, cycles));
    fixture_exit(exit, ACCEPTED.load(Ordering::Relaxed))
}

fn fixture_exit(exit: AppExit, accepted: bool) -> ExitCode {
    match exit {
        AppExit::Success if accepted => ExitCode::SUCCESS,
        AppExit::Success => ExitCode::FAILURE,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(visible: Option<bool>, presented: bool) -> Sample {
        Sample {
            visible,
            presented,
            ..Sample::default()
        }
    }

    /// ADR-11635: the Deck runs (Wayland, no visibility reported, every frame
    /// waiting out the acquire timeout) no longer count as shown; before the fix `None` passed.
    #[test]
    fn timed_out_or_unreported_frames_are_not_on_screen() {
        let wayland_timeouts = [sample(None, false); 51];
        let deck = on_screen(&wayland_timeouts, 430, 425);
        assert!(!deck.visibility_reported);
        assert!(deck.acquires_dominated, "{deck:?}");
        assert!(
            !deck.pass(),
            "timeouts on every frame are not a present pass: {deck:?}"
        );
        // Presents in every stage but most acquires failing still fails.
        assert!(!on_screen(&[sample(None, true); 51], 430, 215).pass());
        // A stage that never presented fails even with few failed acquires.
        let mut one_dark = [sample(None, true); 51];
        one_dark[7].presented = false;
        assert!(!on_screen(&one_dark, 430, 3).pass());
        // Where the platform reports visibility, `None` at a sample is not `Some(true)`.
        let mut x11 = [sample(Some(true), true); 51];
        x11[20].visible = None;
        assert!(!on_screen(&x11, 430, 0).pass());
        x11[20].visible = Some(false);
        assert!(!on_screen(&x11, 430, 0).pass());
        assert!(!on_screen(&[], 430, 0).pass(), "no sample, nothing shown");
    }

    #[test]
    fn presented_frames_are_on_screen() {
        let wayland = on_screen(&[sample(None, true); 51], 430, 2);
        assert!(wayland.pass(), "Wayland: presents in every stage: {wayland:?}");
        assert_eq!(wayland.stages_presented, 51);
        let x11 = on_screen(&[sample(Some(true), true); 51], 430, 214);
        assert!(x11.pass(), "under half failed: {x11:?}");
    }

    /// 51 samples (changes 0-50) with `rss(change)` and `commit(change)` bytes.
    fn memory(rss: impl Fn(u64) -> Option<u64>, commit: impl Fn(u64) -> Option<u64>) -> Vec<Sample> {
        (0..=50)
            .map(|change| Sample {
                change,
                rss: rss(change),
                commit: commit(change),
                ..Sample::default()
            })
            .collect()
    }

    const MIB: u64 = 1 << 20;

    /// ADR-12340 leak shape: the DX12 per-stage renderer leak grew private commit by about
    /// 2.7 GiB over fifty changes while the trimmed working set barely moved. The resident bar
    /// alone passed that; the commit bar fails it.
    #[test]
    fn committed_growth_fails_even_when_the_working_set_is_trimmed() {
        let samples = memory(
            |c| Some(500 * MIB + (c % 3) * MIB),
            |c| Some(1_280 * MIB + c * 55 * MIB),
        );
        assert!(within_slack(slope_after_baseline(&samples, |s| s.rss)));
        let bar = leak_bar(&samples);
        assert_eq!(bar.measure, LeakMeasure::PrivateCommit);
        assert!(!bar.flat, "{bar:?}");
        assert!(bar.slope.is_some_and(|b| b > 50.0 * MIB as f64), "{bar:?}");
    }

    /// The Windows misses after the ADR-12296 fix: the working set climbed about 0.9 MB per change
    /// while private commit stayed level; that is not a leak and passes the commit bar.
    #[test]
    fn working_set_warm_up_with_level_commit_passes() {
        let samples = memory(
            |c| Some(430 * MIB + c * 900_000),
            |c| Some(1_250 * MIB - (c % 2) * MIB),
        );
        assert!(!within_slack(slope_after_baseline(&samples, |s| s.rss)));
        let bar = leak_bar(&samples);
        assert_eq!(bar.measure, LeakMeasure::PrivateCommit);
        assert!(bar.flat, "{bar:?}");
    }

    /// Off Windows there is no commit figure: the bar is resident memory, exactly as before.
    #[test]
    fn without_commit_figures_the_bar_is_resident_memory() {
        let growing = memory(|c| Some(400 * MIB + c * MIB), |_| None);
        let bar = leak_bar(&growing);
        assert_eq!(bar.measure, LeakMeasure::Resident);
        assert!(!bar.flat, "{bar:?}");
        let level = memory(|c| Some(400 * MIB + (c % 4) * MIB), |_| None);
        assert!(leak_bar(&level).flat);
        assert_eq!(LeakMeasure::Resident.name(), "resident");
        assert_eq!(LeakMeasure::PrivateCommit.name(), "private_commit");
        assert_eq!(LeakMeasure::Footprint.name(), "phys_footprint");
    }

    /// One failed commit query after the baseline falls back to the working set, never to no bar.
    #[test]
    fn a_missing_commit_sample_falls_back_to_resident_memory() {
        let samples = memory(
            |c| Some(400 * MIB + c * MIB),
            |c| (c != 30).then_some(1_250 * MIB),
        );
        let bar = leak_bar(&samples);
        assert_eq!(bar.measure, LeakMeasure::Resident);
        assert!(!bar.flat, "{bar:?}");
        // A gap before the baseline does not matter.
        let early_gap = memory(|c| Some(400 * MIB + c * MIB), |c| (c != 3).then_some(1_250 * MIB));
        assert_eq!(leak_bar(&early_gap).measure, LeakMeasure::PrivateCommit);
    }

    /// 51 samples (changes 0-50) with `rss(change)` and `footprint(change)` bytes and no commit.
    fn apple(rss: impl Fn(u64) -> Option<u64>, footprint: impl Fn(u64) -> Option<u64>) -> Vec<Sample> {
        apple_over(50, rss, footprint)
    }

    /// [`apple`] over changes 0 to `last`.
    fn apple_over(
        last: u64,
        rss: impl Fn(u64) -> Option<u64>,
        footprint: impl Fn(u64) -> Option<u64>,
    ) -> Vec<Sample> {
        (0..=last)
            .map(|change| Sample {
                change,
                rss: rss(change),
                footprint: footprint(change),
                ..Sample::default()
            })
            .collect()
    }

    /// ADR-12340 macOS leak shape (the ADR-12302 leak): each surface recreation left a
    /// `CAMetalLayer` and its drawables, so the footprint, which counts IOSurface memory, climbed
    /// about 20 MB per change while resident memory barely moved. The resident bar passed that;
    /// the footprint bar fails it.
    #[test]
    fn footprint_growth_fails_even_when_resident_memory_is_level() {
        let samples = apple(
            |c| Some(470 * MIB + (c % 3) * MIB),
            |c| Some(860 * MIB + c * 20 * MIB),
        );
        assert!(within_slack(slope_after_baseline(&samples, |s| s.rss)));
        let bar = leak_bar(&samples);
        assert_eq!(bar.measure, LeakMeasure::Footprint);
        assert!(!bar.flat, "{bar:?}");
        assert!(bar.slope.is_some_and(|b| b > 15.0 * MIB as f64), "{bar:?}");
    }

    /// The Mac misses after the ADR-12302 fix: resident memory still rose about 0.5 MB per change
    /// while the footprint held level; that passes the footprint bar.
    #[test]
    fn resident_warm_up_with_level_footprint_passes() {
        let samples = apple(
            |c| Some(450 * MIB + c * 500_000),
            |c| Some(900 * MIB + (c % 5) * 8 * MIB),
        );
        assert!(!within_slack(slope_after_baseline(&samples, |s| s.rss)));
        let bar = leak_bar(&samples);
        assert_eq!(bar.measure, LeakMeasure::Footprint);
        assert!(bar.flat, "{bar:?}");
    }

    /// One failed footprint query after the baseline falls back to resident memory; private commit,
    /// where every sample has it, is read before the footprint.
    #[test]
    fn footprint_gaps_fall_back_and_commit_comes_first() {
        let gap = apple(|c| Some(400 * MIB + c * MIB), |c| (c != 40).then_some(900 * MIB));
        let bar = leak_bar(&gap);
        assert_eq!(bar.measure, LeakMeasure::Resident);
        assert!(!bar.flat, "{bar:?}");
        let mut both = apple(|_| Some(400 * MIB), |c| Some(900 * MIB + c * 20 * MIB));
        for s in &mut both {
            s.commit = Some(1_250 * MIB);
        }
        let bar = leak_bar(&both);
        assert_eq!(bar.measure, LeakMeasure::PrivateCommit);
        assert!(bar.flat, "{bar:?}");
    }

    /// The Mac footprint's noise (ADR-12424): odd-change samples sometimes carry 100-150 MB of
    /// drawable memory not yet released after the surface recreation. When those land late in the
    /// window, the least-squares slope reads about 2.5 MB per change on a level footprint (runs of
    /// one build read -0.7 to +1.0 MB per change); the median slope stays under the bar.
    fn released_late(c: u64) -> u64 {
        if c % 2 == 1 && c >= 30 { 140 * MIB } else { 0 }
    }

    #[test]
    fn late_drawable_jumps_on_a_level_footprint_pass_the_median_bar() {
        let samples = apple(
            |c| Some(470 * MIB + (c % 3) * MIB),
            |c| Some(1_100 * MIB + (c % 3) * 4 * MIB + released_late(c)),
        );
        let bar = leak_bar(&samples);
        assert_eq!(bar.measure, LeakMeasure::Footprint);
        assert_eq!(bar.measure.estimator(), SlopeEstimator::BlockTheilSen);
        assert!(
            bar.least_squares.is_some_and(|b| b > 2.0 * MIB as f64),
            "the least-squares slope fails this run: {bar:?}"
        );
        assert!(bar.flat, "{bar:?}");
        // Jumps early in the window pull least squares the other way; the median reads level.
        let early = apple(
            |_| Some(470 * MIB),
            |c| Some(1_100 * MIB + if c % 2 == 1 && c < 30 { 140 * MIB } else { 0 }),
        );
        let bar = leak_bar(&early);
        assert!(
            bar.least_squares.is_some_and(|b| b < -2.0 * MIB as f64),
            "{bar:?}"
        );
        assert!(bar.flat && bar.slope.is_some_and(|b| b.abs() < 1.0), "{bar:?}");
    }

    /// The median bar still fails a leak under the same noise: the ADR-12302 revert (about 42 MB
    /// per change), 20 MB per change, twice the slack, and a leak only on odd changes.
    #[test]
    fn leaks_under_drawable_jumps_fail_the_median_bar() {
        for (per_change, at_least) in [
            (42 * MIB, 40.0 * MIB as f64),
            (20 * MIB, 19.0 * MIB as f64),
            (2 * RSS_SLACK_PER_CHANGE as u64, RSS_SLACK_PER_CHANGE as f64),
        ] {
            let samples = apple(
                |_| Some(470 * MIB),
                |c| Some(1_100 * MIB + c * per_change + released_late(c)),
            );
            let bar = leak_bar(&samples);
            assert!(!bar.flat, "{per_change} B/change: {bar:?}");
            assert!(
                bar.slope.is_some_and(|b| b > at_least),
                "{per_change} B/change: {bar:?}"
            );
        }
        // 2 MB lost at every odd change: 1 MB per change on average.
        let odd_only = apple(
            |_| Some(470 * MIB),
            |c| Some(1_100 * MIB + c / 2 * 2 * MIB + released_late(c)),
        );
        let bar = leak_bar(&odd_only);
        assert!(
            !bar.flat && bar.slope.is_some_and(|b| b > 0.9 * MIB as f64),
            "{bar:?}"
        );
    }

    /// The Mac footprint under a background compile (ADR-12424): a real 120 KiB per change, native
    /// CPU memory stepping up 7 MiB at changes 25 and 45, and two extra drawables (56 MiB) at the
    /// odd samples of changes 30-60. Over fifty changes the steps and the shifted drawable mix read
    /// as more than twice the slack; over 300 the median slope reads the 120 KiB, and still fails
    /// the ADR-12302 revert's 42 MiB per change and a leak of twice the slack.
    fn under_load(c: u64) -> u64 {
        let steps = 7 * MIB * (u64::from(c >= 25) + u64::from(c >= 45));
        let drawables = if c % 2 == 1 && (30..=60).contains(&c) {
            56 * MIB
        } else {
            0
        };
        1_000 * MIB + c * (120 << 10) + steps + drawables
    }

    #[test]
    fn bounded_steps_spread_over_three_hundred_changes_pass_the_median_bar() {
        let fifty = leak_bar(&apple_over(50, |_| Some(470 * MIB), |c| Some(under_load(c))));
        assert!(
            !fifty.flat && fifty.slope.is_some_and(|b| b > 2.0 * RSS_SLACK_PER_CHANGE as f64),
            "fifty changes read the steps as a trend: {fifty:?}"
        );
        let long = leak_bar(&apple_over(300, |_| Some(470 * MIB), |c| Some(under_load(c))));
        assert!(long.flat, "{long:?}");
        assert!(
            long.slope
                .is_some_and(|b| (b - f64::from(120 << 10)).abs() < 8_192.0),
            "the median reads the underlying 120 KiB per change: {long:?}"
        );
        for (per_change, at_least) in [
            (42 * MIB, 40.0 * MIB as f64),
            (2 * RSS_SLACK_PER_CHANGE as u64, RSS_SLACK_PER_CHANGE as f64),
        ] {
            let leak = leak_bar(&apple_over(
                300,
                |_| Some(470 * MIB),
                |c| Some(under_load(c) + c * per_change),
            ));
            assert!(
                !leak.flat && leak.slope.is_some_and(|b| b > at_least),
                "{per_change} B/change: {leak:?}"
            );
        }
    }

    /// A Mac run under a background compile (ADR-12424): the graphics ledger grew once by about
    /// 410 MB at change 84 and stayed there, on a 30 KiB per change trend with the drawable levels
    /// alternating by sample. One Theil-Sen slope over changes 10-300 read that run at 1.4 MB per
    /// change (this shape: about 400 KiB); the median of the five block slopes reads the trend, and a
    /// leak on top still fails.
    fn one_step(c: u64) -> u64 {
        let step = if c >= 84 { 410 * MIB } else { 0 };
        1_000 * MIB + c * (30 << 10) + (c % 2) * (c % 3) * 28 * MIB + step
    }

    #[test]
    fn a_one_time_step_passes_the_block_median_bar_and_a_leak_on_it_fails() {
        let samples = apple_over(300, |_| Some(470 * MIB), |c| Some(one_step(c)));
        let whole = median_slope(&points_after_baseline(&samples, |s| s.footprint));
        assert!(
            whole.is_some_and(|b| b > RSS_SLACK_PER_CHANGE as f64),
            "one median over the whole window fails the step: {whole:?}"
        );
        let bar = leak_bar(&samples);
        assert!(bar.flat, "{bar:?}");
        assert!(
            bar.slope
                .is_some_and(|b| (b - f64::from(30 << 10)).abs() < 8_192.0),
            "{bar:?}"
        );
        for (per_change, at_least) in [
            (42 * MIB, 40.0 * MIB as f64),
            (2 * RSS_SLACK_PER_CHANGE as u64, RSS_SLACK_PER_CHANGE as f64),
        ] {
            let leak = leak_bar(&apple_over(
                300,
                |_| Some(470 * MIB),
                |c| Some(one_step(c) + c * per_change),
            ));
            assert!(
                !leak.flat && leak.slope.is_some_and(|b| b > at_least),
                "{per_change} B/change: {leak:?}"
            );
        }
        // 20 MB lost every fourth change, 5 MB per change on average, shows in every block.
        let bursts = leak_bar(&apple_over(
            300,
            |_| Some(470 * MIB),
            |c| Some(one_step(c) + c / 4 * 20 * MIB),
        ));
        assert!(
            !bursts.flat && bursts.slope.is_some_and(|b| b > 4.0 * MIB as f64),
            "{bursts:?}"
        );
    }

    #[test]
    fn block_median_slope_splits_long_runs_into_an_odd_number_of_blocks() {
        let line =
            |n: usize, per: f64| -> Vec<(f64, f64)> { (0..n).map(|x| (x as f64, per * x as f64)).collect() };
        // Fifty-change runs (41 points) and anything under 150 points are one block.
        let mut short = line(41, 2.0);
        short[30].1 += 1e6;
        assert_eq!(block_median_slope(&short), median_slope(&short));
        let mut hundred = line(120, 2.0);
        hundred[60].1 += 1e6;
        assert_eq!(block_median_slope(&hundred), median_slope(&hundred));
        // 291 points (300 changes) are five blocks; a step in two of them leaves three on the line.
        let mut long = line(291, 2.0);
        for (x, p) in long.iter_mut().enumerate() {
            p.1 += if x >= 40 { 1e9 } else { 0.0 } + if x >= 150 { 1e9 } else { 0.0 };
        }
        assert_eq!(block_median_slope(&long), Some(2.0));
        assert!(median_slope(&long).is_some_and(|b| b > 1e6));
        assert_eq!(block_median_slope(&[]), None);
    }

    /// Windows and Linux keep the least-squares bar: the same samples read through private commit or
    /// resident memory report the same slope as before.
    #[test]
    fn only_the_footprint_reads_the_median_slope() {
        assert_eq!(LeakMeasure::Resident.estimator(), SlopeEstimator::LeastSquares);
        assert_eq!(
            LeakMeasure::PrivateCommit.estimator(),
            SlopeEstimator::LeastSquares
        );
        assert_eq!(SlopeEstimator::LeastSquares.name(), "least_squares");
        assert_eq!(SlopeEstimator::BlockTheilSen.name(), "block_theil_sen");
        let samples = memory(|c| Some(400 * MIB + released_late(c)), |_| None);
        let bar = leak_bar(&samples);
        assert_eq!(bar.measure, LeakMeasure::Resident);
        assert_eq!(bar.slope, slope_after_baseline(&samples, |s| s.rss));
        assert_eq!(bar.slope, bar.least_squares);
        assert!(!bar.flat, "{bar:?}");
    }

    #[test]
    fn median_slope_reads_the_line_through_most_points() {
        let line: Vec<(f64, f64)> = (0..20)
            .map(|x| (f64::from(x), 3.0 * f64::from(x) + 7.0))
            .collect();
        assert_eq!(median_slope(&line), Some(3.0));
        // Least squares sums the means first, so it is exact only to rounding.
        assert!(slope(&line).is_some_and(|b| (b - 3.0).abs() < 1e-9));
        // Five far points out of twenty leave the median on the line; least squares moves.
        let mut outliers = line.clone();
        for p in outliers.iter_mut().skip(15) {
            p.1 += 1_000.0;
        }
        assert_eq!(median_slope(&outliers), Some(3.0));
        assert!(slope(&outliers).is_some_and(|b| b > 10.0));
        // An even number of pairwise slopes takes the mean of the middle two.
        assert_eq!(median_slope(&[(0.0, 0.0), (1.0, 1.0), (2.0, 4.0)]), Some(2.0));
        assert_eq!(median_slope(&[(0.0, 0.0), (1.0, 2.0)]), Some(2.0));
        assert_eq!(median_slope(&[(0.0, 0.0), (0.0, 5.0)]), None, "no distinct x");
        assert_eq!(median_slope(&[(1.0, 1.0)]), None);
        assert_eq!(median_slope(&[]), None);
    }

    #[test]
    fn vm_arrays_are_empty_without_apple_figures() {
        let samples = apple(|_| Some(470 * MIB), |_| Some(900 * MIB));
        assert_eq!(vm_arrays(&samples), "");
        let mut with_vm = samples;
        with_vm[1].vm = Some(regia::platform::VmAccounting {
            phys_footprint: 900,
            internal: 1,
            compressed: 2,
            purgeable_volatile_pmap: 3,
            footprint_peak: Some(4),
            purgeable_nonvolatile: None,
            graphics_footprint: Some(5),
            graphics_footprint_compressed: Some(6),
            media_footprint: Some(7),
        });
        let json = format!("{{{}\"end\":0}}", vm_arrays(&with_vm[..3]));
        assert_eq!(
            json,
            "{\"vm_internal_bytes\":[null,1,null],\"vm_compressed_bytes\":[null,2,null],\
             \"vm_purgeable_volatile_bytes\":[null,3,null],\"vm_purgeable_nonvolatile_bytes\":[null,null,null],\
             \"vm_graphics_footprint_bytes\":[null,5,null],\"vm_graphics_compressed_bytes\":[null,6,null],\
             \"vm_media_footprint_bytes\":[null,7,null],\"vm_footprint_peak_bytes\":[null,4,null],\"end\":0}"
        );
    }

    #[test]
    fn a_clean_exit_without_a_passing_verdict_still_fails() {
        assert_eq!(fixture_exit(AppExit::Success, false), ExitCode::FAILURE);
        assert_eq!(fixture_exit(AppExit::Success, true), ExitCode::SUCCESS);
        let error = std::num::NonZeroU8::new(7).expect("nonzero test code");
        assert_eq!(fixture_exit(AppExit::Error(error), false), ExitCode::from(7));
        assert_eq!(fixture_exit(AppExit::Error(error), true), ExitCode::from(7));
    }
}
