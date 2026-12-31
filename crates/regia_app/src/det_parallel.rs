// SPDX-License-Identifier: MPL-2.0
//! Deterministic parallel schedule executor (ADR-16078).
//!
//! [`DeterministicParallelExecutor`] runs the systems of one schedule in waves. A wave holds systems whose
//! world access is pairwise compatible and that have no ordering edge between them, so the world state
//! after a wave does not depend on which system finished first. Three rules make the rest of the
//! observable state independent of thread timing:
//!
//! - **Entity allocation.** `Commands::spawn` takes an id from the world's atomic allocator while the system
//!   runs, so two spawning systems racing on two threads would swap ids. Every system with deferred buffers
//!   (`Commands`, `Deferred<T>`) and every `!Send` system runs on the calling thread (the *main lane*), in
//!   schedule index order, and the wave levelling keeps deferred systems in index order across waves too.
//!   The allocation sequence is then the same as the single-threaded executor's.
//! - **Command application.** Buffers are applied at `ApplyDeferred` points and at the end of the run, one
//!   system after another in schedule index order, on the calling thread.
//! - **Barriers.** `ApplyDeferred` and exclusive systems end a segment: nothing runs alongside them.
//!
//! The plan needs the schedule's ordering edges and whether it has run conditions. Both live in fields of
//! [`SystemSchedule`] that bevy keeps private, so [`DetPlanPass`], a build pass, records them while the
//! schedule is built. A schedule with any run condition is handed whole to an inner
//! [`SingleThreadedExecutor`], as is a run with stepping skips; both still run deterministically, only
//! serially.
//!
//! Running a system on a pool thread needs `System::run_unsafe`, and the executable systems are reached through
//! `SystemSchedule::systems_mut`; both are `unsafe` in bevy_ecs, hence the module-level opt-out below. Every
//! block states its invariant.

#![allow(unsafe_code)] // custom SystemExecutor: run_unsafe and systems_mut (docs/04-conventions.md § 5, ADR-16078)

use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, Index};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use regia_core::clock::Instant;
use regia_core::tasks::TaskPool;
use regia_ecs::ecs::error::{BevyError, ErrorContext};
use regia_ecs::ecs::schedule::graph::{DagGroups, DiGraph};
use regia_ecs::ecs::schedule::{
    ApplyDeferred, FixedBitSet, FlattenedDependencies, NodeId, ScheduleBuildError, ScheduleBuildPass,
    ScheduleGraph, SingleThreadedExecutor, SystemExecutor, SystemKey, SystemSchedule, SystemSetKey,
    SystemWithAccess,
};
use regia_ecs::ecs::system::{RunSystemError, System};
use regia_ecs::ecs::world::World;
use regia_ecs::ecs::world::unsafe_world_cell::UnsafeWorldCell;

/// The set of systems in one system set, as [`ScheduleBuildPass::collapse_set`] receives it.
///
/// Spelled through [`DagGroups`] so this crate does not need direct `indexmap` and `bevy_platform`
/// dependencies to name the `IndexSet` type.
type SetSystems =
    <<DagGroups<SystemSetKey, SystemKey> as Deref>::Target as Index<&'static SystemSetKey>>::Output;

/// Error handler signature the schedule passes to its executor.
type ErrorHandler = fn(BevyError, ErrorContext);

/// What one system run produced: the system's own result, or a caught panic payload.
type Outcome = Result<Result<(), RunSystemError>, Box<dyn Any + Send>>;

/// How a schedule under `DeterministicParallelExecutor` ran on its latest update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetMode {
    /// The schedule has not run since the executor was installed or the schedule rebuilt.
    #[default]
    Pending,
    /// Systems ran in parallel waves.
    Parallel,
    /// The schedule has run conditions, so it ran on the inner single-threaded executor.
    SerialConditions,
    /// The schedule holds a system the plan pass did not record, so it ran single-threaded.
    SerialUnknownSystem,
    /// Stepping skipped systems this run, so it ran single-threaded.
    SerialStepping,
}

impl DetMode {
    /// Stable protocol name of the mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Parallel => "parallel",
            Self::SerialConditions => "serial_conditions",
            Self::SerialUnknownSystem => "serial_unknown_system",
            Self::SerialStepping => "serial_stepping",
        }
    }
}

/// Plan statistics of one schedule under `DeterministicParallelExecutor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DetStatus {
    /// How the latest run executed.
    pub mode: DetMode,
    /// Systems in the schedule, sync points included.
    pub systems: usize,
    /// Parallel waves per run (0 when the schedule runs serially).
    pub waves: usize,
    /// Most systems in one wave.
    pub widest_wave: usize,
    /// Systems that run on pool threads rather than the calling thread.
    pub pool_systems: usize,
    /// Sum of per-job work on the latest run, in nanoseconds. Work is the time inside the system,
    /// not the time spent waiting for the rest of the wave.
    pub work_ns: u64,
    /// Sum of per-job queue waits plus the calling thread's join waits, in nanoseconds.
    /// A pooled job's queue wait is the time from the start of its wave until the job starts.
    /// The join wait is the time the calling thread spends after its own jobs until the wave's
    /// pool returns. Ordered command application is not included; see `commit_ns`.
    pub wait_ns: u64,
    /// Time spent applying deferred buffers in schedule index order on the latest run, in nanoseconds.
    pub commit_ns: u64,
    /// Jobs that ran in a wave with at least one other job while a pool thread was available.
    pub parallel_jobs: u32,
}

/// One system's time on the latest parallel run. The name lives in [`PlanShared::names`], keyed by
/// `index`, so a frame does not allocate a string per job.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JobSample {
    /// Index into the executable schedule and into [`PlanShared::names`].
    pub(crate) index: u32,
    /// Time inside the system, in nanoseconds.
    pub(crate) work_ns: u64,
    /// Queue wait before the system started, in nanoseconds. The calling thread's join wait is
    /// not stored here; it is part of [`DetStatus::wait_ns`].
    pub(crate) wait_ns: u64,
    /// The job ran on a pool thread.
    pub(crate) pooled: bool,
}

/// State a [`DetPlanPass`] records at build time and its executor reads at run time.
#[derive(Debug, Default)]
pub(crate) struct PlanShared {
    /// Bumped on every schedule build.
    pub(crate) generation: u64,
    /// Any system or system set in the schedule has a run condition.
    has_conditions: bool,
    /// Heap address of each boxed system → its graph key. Executor indices map back through it.
    systems: HashMap<usize, SystemKey>,
    /// Flattened ordering edges `(before, after)` between systems.
    edges: HashSet<(SystemKey, SystemKey)>,
    /// Statistics of the latest run.
    pub(crate) status: DetStatus,
    /// Short names of the executable systems, filled when the count changes.
    pub(crate) names: Vec<String>,
    /// Per-job times of the latest run, in execution order.
    pub(crate) jobs: Vec<JobSample>,
}

/// Shared handle to one schedule's [`PlanShared`].
pub(crate) type PlanHandle = Arc<Mutex<PlanShared>>;

/// Locks a plan handle; a poisoned lock still holds consistent data (every write is a plain store).
pub(crate) fn lock(handle: &PlanHandle) -> MutexGuard<'_, PlanShared> {
    handle.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Heap address of a boxed system, used to match executor indices with graph keys. Zero-sized systems
/// share a dangling address and return `None`.
fn system_addr(system: &dyn System<In = (), Out = ()>) -> Option<usize> {
    if size_of_val(system) == 0 {
        return None;
    }
    Some(core::ptr::from_ref(system).cast::<()>().addr())
}

/// Build pass that records what the deterministic executor needs and the executable schedule keeps
/// private: ordering edges, whether any run condition exists, and the key of each system.
///
/// It adds no edges and changes nothing in the graph. Its place among the build passes does not matter:
/// sync points another pass inserts are recognised by type at plan time, and every edge it records is
/// still an ordering constraint of the final schedule (weak edges dropped later only make the plan more
/// conservative).
#[derive(Debug)]
pub struct DetPlanPass {
    shared: PlanHandle,
}

impl DetPlanPass {
    pub(crate) fn new(shared: PlanHandle) -> Self {
        Self { shared }
    }
}

impl ScheduleBuildPass for DetPlanPass {
    type EdgeOptions = ();

    fn add_dependency(&mut self, _from: NodeId, _to: NodeId, _options: Option<&Self::EdgeOptions>) {}

    fn collapse_set(
        &mut self,
        _set: SystemSetKey,
        _systems: &SetSystems,
        _dependency_flattening: &DiGraph<NodeId>,
    ) -> impl Iterator<Item = (NodeId, NodeId)> {
        core::iter::empty()
    }

    fn build(
        &mut self,
        _world: &mut World,
        graph: &mut ScheduleGraph,
        dependency_flattened: FlattenedDependencies<'_>,
    ) -> Result<(), ScheduleBuildError> {
        let has_conditions = graph
            .systems
            .iter()
            .any(|(_, _, conditions)| !conditions.is_empty())
            || graph
                .system_sets
                .iter()
                .any(|(_, _, conditions)| !conditions.is_empty());
        let systems: HashMap<usize, SystemKey> = graph
            .systems
            .iter()
            .filter_map(|(key, system, _)| system_addr(&**system).map(|addr| (addr, key)))
            .collect();
        let mapped: HashSet<SystemKey> = systems.values().copied().collect();
        let flat = dependency_flattened.graph();
        let mut edges = HashSet::new();
        // Record direct edges between mapped systems and propagate edges across unmapped
        // zero-sized sync points (such as `ApplyDeferred`) so eliding a no-op sync point
        // never drops an ordering constraint.
        let mut stack = Vec::new();
        let mut visited = HashSet::new();
        for node in flat.nodes() {
            if !mapped.contains(&node) {
                continue;
            }
            stack.clear();
            visited.clear();
            for next in flat.neighbors(node) {
                stack.push(next);
            }
            while let Some(cur) = stack.pop() {
                if mapped.contains(&cur) {
                    edges.insert((node, cur));
                } else if visited.insert(cur) {
                    for next in flat.neighbors(cur) {
                        stack.push(next);
                    }
                }
            }
        }
        let mut shared = lock(&self.shared);
        shared.generation += 1;
        shared.has_conditions = has_conditions;
        shared.systems = systems;
        shared.edges = edges;
        shared.status = DetStatus::default();
        shared.names.clear();
        shared.jobs.clear();
        Ok(())
    }
}

/// Where parallel waves run.
#[derive(Debug, Clone)]
pub(crate) enum PoolChoice {
    /// The engine's compute pool.
    Compute,
    /// Every system on the calling thread, in wave order (one thread).
    Inline,
    /// A pool owned by the executor setting.
    Dedicated(Arc<TaskPool>),
}

/// Minimum off-caller work (nanoseconds) for a multi-system wave to justify waking the task pool.
/// Waves below this run inline on the calling thread while still measuring each job's work so a
/// wave whose workload grows switches back to the pool on the next run.
const TINY_WAVE_OFFLOAD_NS: u64 = 10_000;

/// Per-wave state in a parallel plan.
#[derive(Debug)]
struct WaveStep {
    /// Systems that must run on the calling thread, in ascending schedule index order.
    main: Vec<usize>,
    /// `Send`, non-deferred systems eligible to run on pool threads, in ascending index order.
    pool: Vec<usize>,
    /// All systems in this wave (`main` + `pool`), pre-sorted in ascending schedule index order
    /// for zero-allocation inline runs.
    inline_order: Vec<usize>,
    /// Whether each system in `main` has deferred buffers (`has_deferred()`).
    main_deferred: Vec<bool>,
    /// Latest measured work per `pool` system, used to keep the longest job on the calling thread
    /// when `main` is empty.
    pool_work_ns: Vec<u64>,
    /// Latest measured work that would be offloaded to worker threads; starts at `u64::MAX` so
    /// the first run probes on the pool.
    last_offload_ns: u64,
}

impl WaveStep {
    fn new(systems: &[SystemWithAccess], main: Vec<usize>, pool: Vec<usize>) -> Self {
        let mut inline_order = Vec::with_capacity(main.len() + pool.len());
        inline_order.extend_from_slice(&main);
        inline_order.extend_from_slice(&pool);
        inline_order.sort_unstable();
        let main_deferred = main.iter().map(|&idx| systems[idx].has_deferred()).collect();
        let pool_work_ns = vec![0u64; pool.len()];
        Self {
            main,
            pool,
            inline_order,
            main_deferred,
            pool_work_ns,
            last_offload_ns: u64::MAX,
        }
    }

    fn job_count(&self) -> usize {
        self.main.len() + self.pool.len()
    }

    /// Position in `pool` of the job with the largest latest work, kept on the calling thread
    /// when `main` is empty so workers run the shorter sibling jobs.
    fn heaviest_pool_pos(&self) -> usize {
        self.pool_work_ns
            .iter()
            .enumerate()
            .max_by_key(|&(_, ns)| *ns)
            .map_or(0, |(pos, _)| pos)
    }

    /// Updates `pool_work_ns` and `last_offload_ns` from the wave's latest run.
    fn record_times(&mut self, ran: &[Ran]) {
        let mut pool_sum = 0u64;
        let mut pool_max = 0u64;
        for job in ran {
            if let Ok(pos) = self.pool.binary_search(&job.index) {
                self.pool_work_ns[pos] = job.work_ns;
                pool_sum = pool_sum.saturating_add(job.work_ns);
                pool_max = pool_max.max(job.work_ns);
            }
        }
        self.last_offload_ns = if self.main.is_empty() {
            pool_sum.saturating_sub(pool_max)
        } else {
            pool_sum
        };
    }
}

/// One step of a parallel plan.
#[derive(Debug)]
enum Step {
    /// Apply every unapplied deferred buffer in index order.
    Apply,
    /// Run one exclusive system with the whole world.
    Exclusive { index: usize, has_deferred: bool },
    /// Run a single-system wave directly on the calling thread without waking the pool.
    Single { index: usize, has_deferred: bool },
    /// Run two or more systems with pairwise compatible access.
    Wave(WaveStep),
}

/// A schedule plan, rebuilt after every schedule build.
#[derive(Debug)]
enum Plan {
    Serial(DetMode),
    Parallel { len: usize, steps: Vec<Step> },
}

/// Executor that runs conflict-free systems in parallel and gives the same world as
/// [`SingleThreadedExecutor`] for the same schedule order (ADR-16078). See the module docs for the rules.
///
/// Install it through `ScheduleExecutor::DeterministicParallel`, which also adds the [`DetPlanPass`] it
/// depends on and rejects schedules with ambiguous system pairs.
pub struct DeterministicParallelExecutor {
    shared: PlanHandle,
    plan: Option<Plan>,
    serial: SingleThreadedExecutor,
    pool: PoolChoice,
    unapplied: FixedBitSet,
    apply_final_deferred: bool,
    samples: Vec<JobSample>,
}

impl DeterministicParallelExecutor {
    pub(crate) fn new(shared: PlanHandle, pool: PoolChoice) -> Self {
        Self {
            shared,
            plan: None,
            serial: SingleThreadedExecutor::new(),
            pool,
            unapplied: FixedBitSet::new(),
            apply_final_deferred: true,
            samples: Vec::new(),
        }
    }

    fn set_mode(&self, mode: DetMode) {
        let mut shared = lock(&self.shared);
        if shared.status.mode != mode {
            shared.status = DetStatus {
                mode,
                ..DetStatus::default()
            };
        }
    }
}

fn is_apply_deferred(system: &SystemWithAccess) -> bool {
    system.system_type() == TypeId::of::<ApplyDeferred>()
}

fn is_barrier(system: &SystemWithAccess) -> bool {
    system.access().is_exclusive()
}

/// Builds the plan for the executable schedule from what the build pass recorded.
fn build_plan(systems: &[SystemWithAccess], shared: &mut PlanShared) -> Plan {
    if shared.has_conditions {
        return Plan::Serial(DetMode::SerialConditions);
    }
    let mut keys = Vec::with_capacity(systems.len());
    for system in systems {
        if is_apply_deferred(system) {
            keys.push(None);
            continue;
        }
        let key = system_addr(&**system.system()).and_then(|addr| shared.systems.get(&addr).copied());
        match key {
            Some(key) => keys.push(Some(key)),
            None => return Plan::Serial(DetMode::SerialUnknownSystem),
        }
    }

    let mut steps = Vec::new();
    let mut status = DetStatus {
        mode: DetMode::Parallel,
        systems: systems.len(),
        ..DetStatus::default()
    };
    let mut segment: Vec<usize> = Vec::new();
    let mut has_pending_deferred = false;
    let flush = |segment: &mut Vec<usize>, steps: &mut Vec<Step>, status: &mut DetStatus| {
        level_segment(systems, &keys, &shared.edges, segment, steps, status);
        segment.clear();
    };
    for (index, system) in systems.iter().enumerate() {
        if is_apply_deferred(system) {
            if has_pending_deferred {
                flush(&mut segment, &mut steps, &mut status);
                steps.push(Step::Apply);
                has_pending_deferred = false;
            }
            // No system since the last `ApplyDeferred` carries deferred buffers, so this sync
            // point is a no-op; leaving `segment` open lets independent systems on both sides
            // fuse into one wave while `shared.edges` preserves ordering across it.
        } else if is_barrier(system) {
            flush(&mut segment, &mut steps, &mut status);
            let has_deferred = system.has_deferred();
            steps.push(Step::Exclusive { index, has_deferred });
            has_pending_deferred |= has_deferred;
        } else {
            has_pending_deferred |= system.has_deferred();
            segment.push(index);
        }
    }
    flush(&mut segment, &mut steps, &mut status);
    shared.status = status;
    Plan::Parallel {
        len: systems.len(),
        steps,
    }
}

/// Splits one barrier-free segment into waves by levels.
///
/// A system's level is one more than the highest level of any earlier system in the segment that it
/// conflicts with or has an ordering edge from. A system with deferred buffers is also never placed below
/// the previous deferred system, which keeps those systems (and their entity allocations) in index order.
fn level_segment(
    systems: &[SystemWithAccess],
    keys: &[Option<SystemKey>],
    edges: &HashSet<(SystemKey, SystemKey)>,
    segment: &[usize],
    steps: &mut Vec<Step>,
    status: &mut DetStatus,
) {
    if segment.is_empty() {
        return;
    }
    let mut levels = vec![0usize; segment.len()];
    let mut last_deferred = 0usize;
    let mut top = 0usize;
    for (pos, &j) in segment.iter().enumerate() {
        let system_j = &systems[j];
        let mut level = 0usize;
        for (earlier, &i) in segment[..pos].iter().enumerate() {
            let ordered = match (keys[i], keys[j]) {
                (Some(a), Some(b)) => edges.contains(&(a, b)),
                _ => false,
            };
            if ordered || !systems[i].access().is_compatible(system_j.access()) {
                level = level.max(levels[earlier] + 1);
            }
        }
        if system_j.has_deferred() {
            level = level.max(last_deferred);
            last_deferred = level;
        }
        levels[pos] = level;
        top = top.max(level);
    }
    let mut waves: Vec<(Vec<usize>, Vec<usize>)> = vec![(Vec::new(), Vec::new()); top + 1];
    for (pos, &index) in segment.iter().enumerate() {
        let system = &systems[index];
        let (main, pool) = &mut waves[levels[pos]];
        if system.has_deferred() || !system.is_send() {
            main.push(index);
        } else {
            pool.push(index);
        }
    }
    for (main, pool) in waves {
        let total = main.len() + pool.len();
        if total == 0 {
            continue;
        }
        status.waves += 1;
        status.widest_wave = status.widest_wave.max(total);
        status.pool_systems += pool.len();
        if total == 1 {
            let index = main.first().or_else(|| pool.first()).copied().unwrap_or(0);
            let has_deferred = systems[index].has_deferred();
            steps.push(Step::Single { index, has_deferred });
        } else {
            steps.push(Step::Wave(WaveStep::new(systems, main, pool)));
        }
    }
}

/// Runs one system without applying its buffers, catching a panic.
///
/// # Safety
/// `world` must permit the system's declared access, and no system running at the same time may hold
/// conflicting access.
unsafe fn run_one(system: &mut SystemWithAccess, world: UnsafeWorldCell<'_>) -> Outcome {
    let _span = tracing::trace_span!("det_system", name = %system.name()).entered();
    // SAFETY: forwarded from the caller.
    catch_unwind(AssertUnwindSafe(|| unsafe { system.run_unsafe((), world) }))
}

/// Reports one system's outcome to the error handler, as the single-threaded executor does.
fn report(system: &SystemWithAccess, outcome: Outcome, error_handler: ErrorHandler) {
    match outcome {
        Ok(Ok(()) | Err(RunSystemError::Skipped(_))) => {}
        Ok(Err(RunSystemError::Failed(err))) => error_handler(
            err,
            ErrorContext::System {
                name: system.name(),
                last_run: system.get_last_run(),
            },
        ),
        Err(payload) => error_handler(
            BevyError::panic("System panicked", payload),
            ErrorContext::System {
                name: system.name(),
                last_run: system.get_last_run(),
            },
        ),
    }
}

/// Nanoseconds in `duration`, saturated at `u64::MAX`.
fn duration_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Nanoseconds since `start`.
fn elapsed_ns(start: Instant) -> u64 {
    duration_ns(start.elapsed())
}

/// One system that has run, with its times. `outcome` is reported by the caller.
struct Ran {
    index: usize,
    outcome: Outcome,
    work_ns: u64,
    wait_ns: u64,
    pooled: bool,
}

/// Runs one system, recording work. A pooled job also records how long it waited after `wave_start`
/// before it started. The span is entered inside this function so the pool future does not hold a
/// `!Send` span guard.
///
/// # Safety
/// `world` must permit the system's declared access, and no system running at the same time may hold
/// conflicting access.
unsafe fn time_job(
    system: &mut SystemWithAccess,
    world: UnsafeWorldCell<'_>,
    index: usize,
    wave_start: Instant,
    pooled: bool,
) -> Ran {
    let _span = tracing::debug_span!("det_job").entered();
    let start = Instant::now();
    let wait_ns = if pooled {
        duration_ns(start.saturating_duration_since(wave_start))
    } else {
        0
    };
    // SAFETY: forwarded from the caller.
    let outcome = unsafe { run_one(system, world) };
    Ran {
        index,
        outcome,
        work_ns: elapsed_ns(start),
        wait_ns,
        pooled,
    }
}

/// Applies the buffers of every system in `unapplied`, in index order.
fn apply_unapplied(
    systems: &mut [SystemWithAccess],
    unapplied: &mut FixedBitSet,
    world: &mut World,
    error_handler: ErrorHandler,
) {
    let _span = tracing::debug_span!("det_commit").entered();
    for index in unapplied.ones() {
        let system = &mut systems[index];
        let result = catch_unwind(AssertUnwindSafe(|| system.apply_deferred(world)));
        if let Err(payload) = result {
            error_handler(
                BevyError::panic("Encountered a panic while applying system buffers", payload),
                ErrorContext::System {
                    name: system.name(),
                    last_run: system.get_last_run(),
                },
            );
        }
    }
    unapplied.clear();
}

/// Raw pointer to one system in a wave, allowing disjoint mutable access without scanning or
/// allocating reference vectors per wave.
struct SendSystemPtr(*mut SystemWithAccess);

// SAFETY: only `pool` systems (verified `is_send()` during `level_segment`) are wrapped and sent
// across threads; every index in a wave is distinct and `< systems.len()`, and the calling thread
// joins all workers before the `&mut [SystemWithAccess]` borrow ends.
unsafe impl Send for SendSystemPtr {}

impl SendSystemPtr {
    /// # Safety
    /// Caller must ensure `self.0` points to a unique, valid `SystemWithAccess` for the duration
    /// of the wave.
    unsafe fn as_mut<'a>(&mut self) -> &'a mut SystemWithAccess {
        // SAFETY: forwarded from caller.
        unsafe { &mut *self.0 }
    }
}

/// Runs one multi-system wave. Fills `ran` (in ascending schedule index order) and returns
/// `(join_ns, overlapped)`.
///
/// Single-system waves are represented as `Step::Single` and never enter this function. Waves
/// whose latest off-caller work is below [`TINY_WAVE_OFFLOAD_NS`] run inline on the calling
/// thread to avoid task-pool wake/join overhead while still updating their per-job timings.
/// When `wave.main` is empty, the calling thread runs the heaviest `pool` job inline and spawns
/// only the remaining `pool.len() - 1` jobs.
fn run_wave(
    systems: &mut [SystemWithAccess],
    wave: &mut WaveStep,
    world: &mut World,
    pool_choice: &PoolChoice,
    ran: &mut Vec<Ran>,
) -> (u64, bool) {
    ran.clear();
    let total = wave.job_count();
    let can_parallel = !wave.pool.is_empty() && total > 1 && wave.last_offload_ns >= TINY_WAVE_OFFLOAD_NS;
    let task_pool = if can_parallel {
        match pool_choice {
            PoolChoice::Compute => Some(regia_core::tasks::ComputePool::get()),
            PoolChoice::Dedicated(pool) => Some(&**pool),
            PoolChoice::Inline => None,
        }
        .filter(|pool| pool.thread_num() > 0)
    } else {
        None
    };

    let cell = world.as_unsafe_world_cell();
    let base_ptr = systems.as_mut_ptr();
    let wave_start = Instant::now();
    let (join_ns, overlapped) = match task_pool {
        Some(task_pool) => {
            let caller_pool_pos = wave.main.is_empty().then(|| wave.heaviest_pool_pos());
            let mut main_finished = wave_start;
            let pooled = task_pool.scope(|scope| {
                for (pos, &index) in wave.pool.iter().enumerate() {
                    if caller_pool_pos == Some(pos) {
                        continue;
                    }
                    // SAFETY: every index in `wave.pool` is distinct from all other indices in
                    // `wave` and `< systems.len()`.
                    let mut ptr = SendSystemPtr(unsafe { base_ptr.add(index) });
                    scope.spawn(async move {
                        // SAFETY: disjoint system in a pairwise-compatible wave, joined before
                        // `systems` and `world` borrows end.
                        unsafe { time_job(ptr.as_mut(), cell, index, wave_start, true) }
                    });
                }
                if let Some(pos) = caller_pool_pos {
                    let index = wave.pool[pos];
                    // SAFETY: distinct index `< systems.len()`, not spawned above.
                    let system = unsafe { &mut *base_ptr.add(index) };
                    // SAFETY: pairwise-compatible wave and disjoint system from all spawned jobs.
                    let job = unsafe { time_job(system, cell, index, wave_start, false) };
                    ran.push(job);
                    main_finished = Instant::now();
                } else {
                    for &index in &wave.main {
                        // SAFETY: distinct index `< systems.len()`, disjoint from `wave.pool`.
                        let system = unsafe { &mut *base_ptr.add(index) };
                        // SAFETY: pairwise-compatible wave and disjoint system from `wave.pool`.
                        let job = unsafe { time_job(system, cell, index, wave_start, false) };
                        ran.push(job);
                        main_finished = Instant::now();
                    }
                }
            });
            let join_ns = duration_ns(Instant::now().saturating_duration_since(main_finished));
            ran.extend(pooled);
            ran.sort_unstable_by_key(|job| job.index);
            (join_ns, true)
        }
        None => {
            for &index in &wave.inline_order {
                // SAFETY: one system at a time with `world` borrowed mutably, index `< systems.len()`.
                let system = unsafe { &mut *base_ptr.add(index) };
                // SAFETY: sole system running with `world` borrowed mutably.
                let job = unsafe { time_job(system, cell, index, wave_start, false) };
                ran.push(job);
            }
            (0, false)
        }
    };
    wave.record_times(ran);
    (join_ns, overlapped)
}

impl SystemExecutor for DeterministicParallelExecutor {
    fn init(&mut self, schedule: &SystemSchedule) {
        self.serial.init(schedule);
        self.plan = None;
        self.unapplied = FixedBitSet::new();
    }

    fn run(
        &mut self,
        schedule: &mut SystemSchedule,
        world: &mut World,
        skip_systems: Option<&FixedBitSet>,
        error_handler: ErrorHandler,
    ) {
        if skip_systems.is_some() {
            self.set_mode(DetMode::SerialStepping);
            self.serial.run(schedule, world, skip_systems, error_handler);
            return;
        }
        // SAFETY: the executor only calls `System` methods on the returned systems and never replaces,
        // reorders or removes them.
        let systems = unsafe { schedule.systems_mut() };
        let stale = match &self.plan {
            None => true,
            Some(Plan::Parallel { len, .. }) => *len != systems.len(),
            Some(Plan::Serial(_)) => false,
        };
        if stale {
            let plan = build_plan(systems, &mut lock(&self.shared));
            self.unapplied = FixedBitSet::with_capacity(systems.len());
            self.plan = Some(plan);
        }
        let Some(Plan::Parallel { steps, .. }) = self.plan.as_mut() else {
            if let Some(Plan::Serial(mode)) = &self.plan {
                self.set_mode(*mode);
            }
            let started = Instant::now();
            self.serial.run(schedule, world, None, error_handler);
            let work_ns = elapsed_ns(started);
            let mut shared = lock(&self.shared);
            shared.status.work_ns = work_ns;
            shared.status.wait_ns = 0;
            shared.status.commit_ns = 0;
            shared.status.parallel_jobs = 0;
            shared.jobs.clear();
            return;
        };

        let _span = tracing::info_span!("det_parallel_schedule").entered();
        self.samples.clear();
        let mut wave_ran: Vec<Ran> = Vec::new();
        let mut work_ns = 0u64;
        let mut wait_ns = 0u64;
        let mut commit_ns = 0u64;
        let mut parallel_jobs = 0u32;
        for step in steps.iter_mut() {
            match step {
                Step::Apply => {
                    if !self.unapplied.is_clear() {
                        let started = Instant::now();
                        apply_unapplied(systems, &mut self.unapplied, world, error_handler);
                        commit_ns += elapsed_ns(started);
                    }
                }
                Step::Exclusive { index, has_deferred } => {
                    let system = &mut systems[*index];
                    let _span = tracing::debug_span!("det_job").entered();
                    let started = Instant::now();
                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        system.run_without_applying_deferred((), world)
                    }));
                    let job_work = elapsed_ns(started);
                    report(system, outcome, error_handler);
                    if *has_deferred {
                        self.unapplied.insert(*index);
                    }
                    work_ns += job_work;
                    self.samples.push(JobSample {
                        index: u32::try_from(*index).unwrap_or(u32::MAX),
                        work_ns: job_work,
                        wait_ns: 0,
                        pooled: false,
                    });
                }
                Step::Single { index, has_deferred } => {
                    let _wave_span = tracing::debug_span!("det_wave", jobs = 1usize).entered();
                    let system = &mut systems[*index];
                    let cell = world.as_unsafe_world_cell();
                    let wave_start = Instant::now();
                    // SAFETY: sole system running with `world` borrowed mutably.
                    let job = unsafe { time_job(system, cell, *index, wave_start, false) };
                    report(system, job.outcome, error_handler);
                    if *has_deferred {
                        self.unapplied.insert(*index);
                    }
                    work_ns += job.work_ns;
                    self.samples.push(JobSample {
                        index: u32::try_from(*index).unwrap_or(u32::MAX),
                        work_ns: job.work_ns,
                        wait_ns: 0,
                        pooled: false,
                    });
                }
                Step::Wave(wave) => {
                    let jobs = wave.job_count();
                    let _span = tracing::debug_span!("det_wave", jobs).entered();
                    let (join_ns, overlapped) = run_wave(systems, wave, world, &self.pool, &mut wave_ran);
                    if overlapped {
                        parallel_jobs += u32::try_from(jobs).unwrap_or(u32::MAX);
                    }
                    wait_ns += join_ns;
                    for job in wave_ran.drain(..) {
                        report(&systems[job.index], job.outcome, error_handler);
                        if let Ok(pos) = wave.main.binary_search(&job.index)
                            && wave.main_deferred[pos]
                        {
                            self.unapplied.insert(job.index);
                        }
                        work_ns += job.work_ns;
                        wait_ns += job.wait_ns;
                        self.samples.push(JobSample {
                            index: u32::try_from(job.index).unwrap_or(u32::MAX),
                            work_ns: job.work_ns,
                            wait_ns: job.wait_ns,
                            pooled: job.pooled,
                        });
                    }
                }
            }
        }
        if self.apply_final_deferred && !self.unapplied.is_clear() {
            let started = Instant::now();
            apply_unapplied(systems, &mut self.unapplied, world, error_handler);
            commit_ns += elapsed_ns(started);
        }
        let mut shared = lock(&self.shared);
        if shared.names.len() != systems.len() {
            shared.names.clear();
            shared
                .names
                .extend(systems.iter().map(|system| system.name().shortname().to_string()));
        }
        std::mem::swap(&mut shared.jobs, &mut self.samples);
        shared.status.work_ns = work_ns;
        shared.status.wait_ns = wait_ns;
        shared.status.commit_ns = commit_ns;
        shared.status.parallel_jobs = parallel_jobs;
    }

    fn set_apply_final_deferred(&mut self, value: bool) {
        self.apply_final_deferred = value;
        self.serial.set_apply_final_deferred(value);
    }
}
