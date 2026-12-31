// SPDX-License-Identifier: MPL-2.0
//! Process-wide concurrency and scratch reservations for shader and pipeline compilation.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};

use serde::Serialize;

const MIB: u64 = 1 << 20;
const LANE_BYTES: u64 = 256 * MIB;

/// Startup overrides for the process's compile budget. Install before initializing the renderer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompileBudget {
    /// Maximum simultaneous compiles. A supplied count also sizes the boot queue and graph pool.
    /// The default follows the boot worker policy.
    pub max_workers: Option<std::num::NonZeroUsize>,
    /// Scratch bytes available for concurrent compiles. Defaults to a quarter of effective RAM.
    /// Each 256 MiB funds one lane, with a minimum of one to allow forward progress.
    pub scratch_bytes: Option<std::num::NonZeroU64>,
}

impl CompileBudget {
    /// Installs the host's policy for warm queues, graph compilers and nested pipeline builders.
    ///
    /// # Errors
    ///
    /// Returns the supplied overrides if another thread installed or first used the budget.
    pub fn install(self) -> Result<(), Self> {
        PROCESS.set(Budget::detect(self)).map_err(|_| self)
    }
}

/// The budget and occupancy shared by every compiler in the process.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct CompileBudgetStats {
    /// Physical memory or a visible OS ceiling, whichever is smaller. Absent if both are unknown.
    pub effective_memory_bytes: Option<u64>,
    /// Scratch allowance used to size the compile lanes.
    pub scratch_budget_bytes: u64,
    /// Process-wide maximum simultaneous compile calls of warm threads. A frame-path compile may
    /// take one slot beyond it while warm threads hold every slot.
    pub max_workers: usize,
    /// Configured worker threads for this warm queue.
    pub queue_workers: usize,
    /// Worker threads requested per async graph cache.
    pub graph_workers: usize,
    /// Live workers of this warm queue, including workers finishing before retirement.
    pub live_queue_workers: usize,
    /// Live material graph workers across all renderers registered with the process.
    pub live_graph_workers: usize,
    /// Maximum additional helper threads in a fork tree started by this queue.
    pub fork_helpers: usize,
    /// Additional warm fork threads alive across queues and budgeted standalone trees.
    pub active_fork_helpers: usize,
    /// Most additional warm fork threads sharing the process helper allowance at once.
    pub peak_fork_helpers: usize,
    /// Compile calls currently holding a reservation.
    pub active_compiles: usize,
    /// Compile calls waiting for another thread to return a slot.
    pub waiting_compiles: usize,
    /// Largest number of simultaneous reservations observed in this process.
    pub peak_compiles: usize,
    /// Estimated transient scratch reserved by active compiles (256 MiB per compile).
    pub reserved_scratch_bytes: u64,
    /// Largest observed process RSS increase over a contiguous interval of compile activity.
    /// Includes concurrent host work and retained results. Absent without a successful OS sample.
    pub peak_compile_rss_growth_bytes: Option<u64>,
}

static PROCESS: OnceLock<Budget> = OnceLock::new();

fn process() -> &'static Budget {
    PROCESS.get_or_init(|| Budget::detect(CompileBudget::default()))
}

pub(crate) fn max_workers() -> usize {
    process().workers
}

pub(crate) fn fixed_workers() -> bool {
    process().fixed_workers
}

pub(crate) fn queue_threads(requested: usize) -> usize {
    requested.max(1).min(process().queue_limit)
}

struct Budget {
    queue_limit: usize,
    fixed_workers: bool,
    limit_standalone_forks: bool,
    helpers: AtomicUsize,
    peak_helpers: AtomicUsize,
    effective_memory: Option<u64>,
    scratch: u64,
    workers: usize,
    state: Mutex<Occupancy>,
    available: Condvar,
}

#[derive(Default)]
struct Occupancy {
    active: usize,
    /// Slots held by threads that are not warm threads (the frame path, host loads).
    frame_active: usize,
    waiting: usize,
    peak: usize,
    start_memory: Option<regia_platform::ProcessMemory>,
    growth: Option<u64>,
}

impl Occupancy {
    fn sample(&mut self, memory: Option<regia_platform::ProcessMemory>) {
        if let (Some(start), Some(now)) = (self.start_memory, memory) {
            let peak = if now.peak_resident_bytes > start.peak_resident_bytes {
                now.peak_resident_bytes
            } else {
                now.resident_bytes
            };
            self.growth = Some(
                self.growth
                    .unwrap_or(0)
                    .max(peak.saturating_sub(start.resident_bytes)),
            );
        }
    }
}

impl Budget {
    fn detect(config: CompileBudget) -> Self {
        let ram = crate::low_memory::system_ram_mib().map(|mib| mib * MIB);
        let limit = regia_platform::process_memory_limit_bytes();
        let memory = ram.into_iter().chain(limit).min();
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let auto =
            crate::pipeline_warm::boot_threads_for(cores, crate::MOBILE_OS, memory.map(|bytes| bytes / MIB));
        let requested = config.max_workers.map_or(auto, |n| n.get());
        let scratch = config.scratch_bytes.map_or_else(
            || {
                memory.map_or_else(
                    || (requested as u64).saturating_mul(LANE_BYTES),
                    |bytes| bytes / 4,
                )
            },
            |n| n.get(),
        );
        let memory_lanes = usize::try_from(scratch / LANE_BYTES).unwrap_or(usize::MAX).max(1);
        let queue_limit = config
            .max_workers
            .map_or(memory_lanes, |n| n.get().min(memory_lanes));
        let workers = requested.min(memory_lanes);
        Self {
            queue_limit,
            fixed_workers: config.max_workers.is_some(),
            limit_standalone_forks: config != CompileBudget::default() || memory_lanes < auto,
            helpers: AtomicUsize::new(0),
            peak_helpers: AtomicUsize::new(0),
            effective_memory: memory,
            scratch,
            workers,
            state: Mutex::default(),
            available: Condvar::new(),
        }
    }
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static COMPILING: Cell<bool> = const { Cell::new(false) };
}

/// A helper can always run inline. Never wait for capacity while a sibling is joining.
pub(crate) struct ForkReservation(Option<&'static Budget>);

impl ForkReservation {
    pub(crate) fn try_take() -> Option<Self> {
        // A slot owner runs nested work inline. It must never join a helper that needs its slot.
        if COMPILING.get() {
            return None;
        }
        let budget = process();
        if !crate::pipeline_warm::on_warm_thread() && !budget.limit_standalone_forks {
            return Some(Self(None));
        }
        let previous = budget
            .helpers
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |helpers| {
                (helpers < budget.workers - 1).then_some(helpers + 1)
            })
            .ok()?;
        budget.peak_helpers.fetch_max(previous + 1, Ordering::Relaxed);
        Some(Self(Some(budget)))
    }
}

impl Drop for ForkReservation {
    fn drop(&mut self) {
        if let Some(budget) = self.0 {
            budget.helpers.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Runs synchronous shader or pipeline compilation under one shared scratch reservation.
/// Use this for host compiler code that calls a backend directly. Nested calls on this thread
/// share the reservation. Pipeline fork helpers run inline inside it. Submit dependent jobs and
/// wait for their completion outside this callback so they can acquire the last slot.
///
/// Warm threads wait while the budget's slots are all held. A thread that is not a warm thread
/// (the frame path) waits only behind another such thread: while warm threads hold every slot
/// it takes one beyond the budget. A real wait is counted for the calling thread
/// ([`crate::shared_build_waits`], `slot_count`).
pub fn with_compile_slot<R>(f: impl FnOnce() -> R) -> R {
    if COMPILING.get() {
        return f();
    }
    let _span = tracing::trace_span!("pipeline_compile_slot").entered();
    let budget = process();
    let warm = crate::pipeline_warm::on_warm_thread();
    // Warm threads (workers, graph builders, their fork helpers) share the budget. A frame-path
    // thread may take one slot beyond it while warm threads hold every slot: otherwise a frame
    // that compiles one pipeline waits for a background compile to end (a stage change while
    // the map warm runs). Frame-path compiles still queue behind each other, so the overshoot
    // is at most one lane of scratch.
    let full = |s: &Occupancy| s.active >= budget.workers && (warm || s.frame_active > 0);
    let mut state = budget.state.lock().unwrap_or_else(PoisonError::into_inner);
    let mut waited = None;
    if full(&state) {
        let started = std::time::Instant::now();
        state.waiting += 1;
        state = budget
            .available
            .wait_while(state, |s| full(s))
            .unwrap_or_else(PoisonError::into_inner);
        state.waiting -= 1;
        waited = Some(started.elapsed());
    }
    let memory = regia_platform::process_memory();
    if state.active == 0 {
        state.start_memory = memory;
    }
    state.sample(memory);
    state.active += 1;
    if !warm {
        state.frame_active += 1;
    }
    state.peak = state.peak.max(state.active);
    drop(state);
    if let Some(waited) = waited {
        crate::frame_stats::note_slot_wait(waited);
    }
    COMPILING.set(true);
    struct Reservation(&'static Budget, bool);
    impl Drop for Reservation {
        fn drop(&mut self) {
            COMPILING.set(false);
            let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.sample(regia_platform::process_memory());
            state.active -= 1;
            if !self.1 {
                state.frame_active -= 1;
            }
            drop(state);
            // Warm and frame-path waiters wait on different conditions: wake all so the one
            // that may proceed does.
            self.0.available.notify_all();
        }
    }
    let _reservation = Reservation(budget, warm);
    f()
}

/// Raw device constructors used by render passes that borrow the backend directly.
pub(crate) trait CompileDevice {
    fn compile_shader_module(&self, desc: wgpu::ShaderModuleDescriptor<'_>) -> wgpu::ShaderModule;
    /// Caller-tracked so the pipeline manifest names the engine site that creates the pipeline.
    #[track_caller]
    fn compile_render_pipeline(&self, desc: &wgpu::RenderPipelineDescriptor<'_>) -> wgpu::RenderPipeline;
    /// Caller-tracked so the pipeline manifest names the engine site that creates the pipeline.
    #[track_caller]
    fn compile_compute_pipeline(&self, desc: &wgpu::ComputePipelineDescriptor<'_>) -> wgpu::ComputePipeline;
}

/// File name and line of `site`, for a pipeline whose descriptor carried no label.
///
/// The create ring keeps 64 bytes. A path's last component plus the line fits; a longer name is
/// cut by the ring the same way any other label is.
pub(crate) fn site_pipeline_label(site: &std::panic::Location<'_>) -> String {
    let file = site.file();
    let name = file
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(file);
    let mut label = String::with_capacity(name.len() + 8);
    label.push_str(name);
    label.push(':');
    let _ = std::fmt::Write::write_fmt(&mut label, format_args!("{}", site.line()));
    label
}

/// `None` when `label` already names the pipeline. Otherwise the calling site, so the wgpu
/// object, the pipeline manifest and the create ring never store a blank label (ADR-16432).
pub(crate) fn blank_pipeline_label(label: Option<&str>, site: &std::panic::Location<'_>) -> Option<String> {
    if label.is_some_and(|text| !text.is_empty()) {
        None
    } else {
        Some(site_pipeline_label(site))
    }
}

/// `desc` with `label` in place of its own. The result borrows `label`, which may be shorter
/// than the descriptor the caller still holds.
pub(crate) fn relabel_render<'a>(
    desc: &wgpu::RenderPipelineDescriptor<'a>,
    label: &'a str,
) -> wgpu::RenderPipelineDescriptor<'a> {
    let mut cloned = desc.clone();
    cloned.label = Some(label);
    cloned
}

/// [`relabel_render`] for a compute pipeline.
pub(crate) fn relabel_compute<'a>(
    desc: &wgpu::ComputePipelineDescriptor<'a>,
    label: &'a str,
) -> wgpu::ComputePipelineDescriptor<'a> {
    let mut cloned = desc.clone();
    cloned.label = Some(label);
    cloned
}

impl CompileDevice for wgpu::Device {
    fn compile_shader_module(&self, desc: wgpu::ShaderModuleDescriptor<'_>) -> wgpu::ShaderModule {
        with_compile_slot(|| self.create_shader_module(desc))
    }

    #[track_caller]
    fn compile_render_pipeline(&self, desc: &wgpu::RenderPipelineDescriptor<'_>) -> wgpu::RenderPipeline {
        let site = std::panic::Location::caller();
        // A direct `compile_render_pipeline` (outside `TrackedDevice`) still names the object.
        // `#[track_caller]` keeps `site` as the engine function that built the descriptor.
        let fallback = blank_pipeline_label(desc.label, site);
        if let Some(label) = fallback.as_deref() {
            let owned = relabel_render(desc, label);
            return compile_labeled_render(self, &owned, site);
        }
        compile_labeled_render(self, desc, site)
    }

    #[track_caller]
    fn compile_compute_pipeline(&self, desc: &wgpu::ComputePipelineDescriptor<'_>) -> wgpu::ComputePipeline {
        let site = std::panic::Location::caller();
        let fallback = blank_pipeline_label(desc.label, site);
        if let Some(label) = fallback.as_deref() {
            let owned = relabel_compute(desc, label);
            return compile_labeled_compute(self, &owned, site);
        }
        compile_labeled_compute(self, desc, site)
    }
}

/// Records `desc` and creates it. `site` is the engine caller, not this function.
fn compile_labeled_render(
    device: &wgpu::Device,
    desc: &wgpu::RenderPipelineDescriptor<'_>,
    site: &'static std::panic::Location<'static>,
) -> wgpu::RenderPipeline {
    crate::pipeline_manifest::note_render(desc, site);
    with_compile_slot(|| device.create_render_pipeline(desc))
}

/// [`compile_labeled_render`] for a compute pipeline.
fn compile_labeled_compute(
    device: &wgpu::Device,
    desc: &wgpu::ComputePipelineDescriptor<'_>,
    site: &'static std::panic::Location<'static>,
) -> wgpu::ComputePipeline {
    crate::pipeline_manifest::note_compute(desc, site);
    with_compile_slot(|| device.create_compute_pipeline(desc))
}

pub(crate) fn stats(queue_workers: usize, live_queue_workers: usize) -> CompileBudgetStats {
    let budget = process();
    let live_graph_workers = regia_platform::gpu_workers()
        .running()
        .iter()
        .filter(|worker| worker.name.starts_with("regia-matgraph-"))
        .count();
    let state = budget.state.lock().unwrap_or_else(PoisonError::into_inner);
    CompileBudgetStats {
        effective_memory_bytes: budget.effective_memory,
        scratch_budget_bytes: budget.scratch,
        max_workers: budget.workers,
        queue_workers,
        graph_workers: crate::graph_pipelines::worker_count(),
        live_queue_workers,
        live_graph_workers,
        fork_helpers: queue_workers.min(budget.workers).saturating_sub(1),
        active_fork_helpers: budget.helpers.load(Ordering::Relaxed),
        peak_fork_helpers: budget.peak_helpers.load(Ordering::Relaxed),
        active_compiles: state.active,
        waiting_compiles: state.waiting,
        peak_compiles: state.peak,
        reserved_scratch_bytes: (state.active as u64).saturating_mul(LANE_BYTES),
        peak_compile_rss_growth_bytes: state.growth,
    }
}

#[cfg(test)]
mod pipeline_label {
    use super::{blank_pipeline_label, site_pipeline_label};

    #[test]
    fn a_blank_label_names_the_call_site() {
        let site = std::panic::Location::caller();
        assert!(blank_pipeline_label(Some("forward"), site).is_none());
        let named = blank_pipeline_label(None, site).expect("a missing label takes the site");
        assert_eq!(named, site_pipeline_label(site));
        assert!(named.contains(':'), "{named}");
        assert!(!named.is_empty());
        let empty = blank_pipeline_label(Some(""), site).expect("an empty label takes the site");
        assert_eq!(empty, named);
    }
}
