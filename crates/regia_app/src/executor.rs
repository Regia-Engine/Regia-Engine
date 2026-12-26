// SPDX-License-Identifier: MPL-2.0
//! Which `bevy_ecs` executor the app's schedules run on (ADR-4933).
//!
//! The multi-threaded executor runs every `Send` system as a task on the compute pool and the
//! main thread waits for the schedule to end. Each system that finishes wakes the executor task,
//! which wakes the workers for the systems it made ready. On a desktop CPU a wake costs a few
//! microseconds. On a phone the pool threads sleep on cores in deep idle states, and many of
//! those are the slow in-order cores, so a frame of a few hundred short systems spends more time
//! handing work between threads than running it (the arena on a Pixel 9 Pro: about 22 ms of
//! systems in a 45 ms update, the main thread on a CPU a third of the frame).
//!
//! [`ScheduleExecutor::platform_default`] is single-threaded on Android and iOS. On desktop Linux,
//! Windows and macOS it is [`ScheduleExecutor::DeterministicParallel`] (ADR-16525): conflict-free
//! systems run in parallel and the world stays identical to the single-threaded executor. Android,
//! iOS and a Steam Deck (`SteamDeck=1`, or a Jupiter/Galileo board) stay single-threaded, because
//! the pool-wake cost on those machines exceeds the overlap (ADR-4933, ADR-10791: the showcase on
//! a Steam Deck took 3.8 ms a frame in the non-render phases on the multi-threaded executor and
//! 2.3 ms on one thread, with the systems' own time equal). Systems still fan out inside
//! themselves through `regia_core::tasks` (`par_chunks`, `scope`).
//!
//! [`ScheduleExecutorSetting`] holds the choice. [`crate::App::update`] applies a changed choice
//! to every schedule before the frame's first schedule runs, and to schedules added later, so a
//! host or the agent (`executor.set`) can switch it between two frames. `REGIA_SCHEDULE_EXECUTOR`
//! overrides the resolved default for every new app (`single_threaded` is the opt-out).
//! [`ScheduleExecutor::DeterministicParallel`] (ADR-16078) keeps the world identical to the
//! single-threaded executor; see [`crate::det_parallel`]. A schedule with ambiguous system pairs
//! is refused, logged once per pair with the component or resource they share, and runs
//! single-threaded (ADR-16559).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regia_core::tasks::TaskPool;
use regia_ecs::ecs::component::ComponentId;
use regia_ecs::ecs::schedule::{
    InternedScheduleLabel, MultiThreadedExecutor, Schedule, Schedules, SingleThreadedExecutor,
};
use regia_ecs::prelude::*;

use crate::det_parallel::{
    self, DetPlanPass, DetStatus, DeterministicParallelExecutor, PlanHandle, PoolChoice,
};

/// The executor kind of every schedule of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScheduleExecutor {
    /// `bevy_ecs`'s multi-threaded executor: systems run as compute-pool tasks, in parallel where
    /// their data access allows.
    MultiThreaded,
    /// `bevy_ecs`'s single-threaded executor: systems run one after another on the thread that
    /// runs the schedule (the main thread), in the same topological order.
    SingleThreaded,
    /// Systems with disjoint data access run in parallel waves; entity allocation, command
    /// application and every other observable effect follow the single-threaded order, so the world
    /// is identical to [`Self::SingleThreaded`] at any thread count (ADR-16078). Requires
    /// ambiguity-free schedules: a schedule with ambiguous pairs is refused and runs single-threaded.
    DeterministicParallel,
}

impl ScheduleExecutor {
    /// The compile-time default: [`Self::DeterministicParallel`] on desktop Linux, Windows and
    /// macOS, [`Self::SingleThreaded`] on Android and iOS (ADR-16525). A Steam Deck is Linux, so
    /// this stays parallel there; [`Self::resolved_default`] reads the Deck at run time.
    #[must_use]
    pub const fn platform_default() -> Self {
        if cfg!(any(target_os = "android", target_os = "ios")) {
            Self::SingleThreaded
        } else {
            Self::DeterministicParallel
        }
    }

    /// The compile-time default for an Android (`true`) or other (`false`) target.
    ///
    /// `false` is the desktop default ([`Self::DeterministicParallel`], ADR-16525). iOS is not
    /// Android; [`Self::platform_default`] is single-threaded there. The parameter is kept so
    /// existing callers keep compiling.
    #[must_use]
    pub const fn default_for(android: bool) -> Self {
        if android {
            Self::SingleThreaded
        } else {
            Self::DeterministicParallel
        }
    }

    /// Threads for a desktop [`Self::DeterministicParallel`] default.
    ///
    /// `min(available_parallelism - 1, 4)`, and at least 1. Zero is not used: a stored `0` means
    /// the engine compute pool, which is wider than this cap. A one-core machine therefore runs
    /// inline on the calling thread.
    #[must_use]
    pub fn desktop_deterministic_threads() -> usize {
        let available = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        available.saturating_sub(1).clamp(1, 4)
    }

    /// The executor a new app requests: [`Self::platform_default`], then a Steam Deck forces
    /// [`Self::SingleThreaded`], then [`SCHEDULE_EXECUTOR_ENV`] wins when it names an executor.
    #[must_use]
    pub fn resolved_default() -> Self {
        Self::resolve_platform(
            env_executor_override().as_deref(),
            on_steam_deck(),
            cfg!(any(target_os = "android", target_os = "ios")),
        )
    }

    /// [`Self::resolved_default`] for a caller that already read the environment and the device.
    ///
    /// `env` is the raw `REGIA_SCHEDULE_EXECUTOR` value. Empty and `default` leave the platform
    /// choice. An unknown name is ignored. `on_steam_deck` and `mobile_os` force
    /// [`Self::SingleThreaded`] unless `env` names an executor.
    #[must_use]
    pub fn resolve_platform(env: Option<&str>, on_steam_deck: bool, mobile_os: bool) -> Self {
        if let Some(raw) = env {
            let name = raw.trim();
            if !name.is_empty() && !name.eq_ignore_ascii_case("default") {
                let lower = name.to_ascii_lowercase();
                if let Some(kind) = Self::parse(&lower) {
                    return kind;
                }
                tracing::warn!(
                    target: "regia_app",
                    "REGIA_SCHEDULE_EXECUTOR={name:?} is not a schedule executor name; using the platform default"
                );
            }
        }
        if mobile_os || on_steam_deck {
            Self::SingleThreaded
        } else {
            Self::DeterministicParallel
        }
    }

    /// The protocol name: `multi_threaded`, `single_threaded` or `deterministic_parallel`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MultiThreaded => "multi_threaded",
            Self::SingleThreaded => "single_threaded",
            Self::DeterministicParallel => "deterministic_parallel",
        }
    }

    /// Parses a protocol name ([`Self::as_str`]).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "multi_threaded" => Some(Self::MultiThreaded),
            "single_threaded" => Some(Self::SingleThreaded),
            "deterministic_parallel" => Some(Self::DeterministicParallel),
            _ => None,
        }
    }
}

/// Process environment variable that overrides [`ScheduleExecutor::resolved_default`].
///
/// `single_threaded`, `multi_threaded` or `deterministic_parallel` (ASCII case is ignored). Empty
/// and `default` leave the platform choice. An unknown value is ignored.
pub const SCHEDULE_EXECUTOR_ENV: &str = "REGIA_SCHEDULE_EXECUTOR";

fn env_executor_override() -> Option<String> {
    let value = regia_core::brand::env_var(SCHEDULE_EXECUTOR_ENV).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// `SteamDeck=1`, or a Linux board whose DMI product name is Jupiter, Galileo, or contains
/// "Steam Deck". Unreadable sysfs is not a Deck.
fn on_steam_deck() -> bool {
    if regia_core::brand::env_var("SteamDeck").ok().as_deref() == Some("1") {
        return true;
    }
    linux_deck_product()
}

fn linux_deck_product() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/sys/devices/virtual/dmi/id/product_name")
            .ok()
            .is_some_and(|name| deck_product_name(&name))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(any(target_os = "linux", test))]
fn deck_product_name(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("Jupiter")
        || name.eq_ignore_ascii_case("Galileo")
        || name.to_ascii_lowercase().contains("steam deck")
}

/// The app's executor choice ([`ScheduleExecutor`]), a resource every [`crate::App`] has.
///
/// Set [`ScheduleExecutorSetting::requested`] (directly or through
/// [`crate::App::set_schedule_executor`]); the next [`crate::App::update`] installs it on every
/// schedule before `First` runs. A schedule nobody switched keeps the executor it was created
/// with (`bevy_ecs`'s multi-threaded one), so a multi-threaded request never touches a
/// schedule that a test or tool gave its own executor. Any other request installs on every
/// schedule. A new app requests [`ScheduleExecutor::resolved_default`] and stores
/// [`ScheduleExecutor::desktop_deterministic_threads`] (ADR-16525). [`ScheduleExecutorSetting::new`]
/// leaves the thread count at 0, which means the engine compute pool.
#[derive(Resource, Debug, Clone)]
pub struct ScheduleExecutorSetting {
    /// The executor the schedules should run on.
    pub requested: ScheduleExecutor,
    /// The executor installed on the schedules in `switched`.
    applied: ScheduleExecutor,
    /// Schedules this setting installed `applied` on.
    switched: HashSet<InternedScheduleLabel>,
    /// How many times a changed request was applied.
    switches: u32,
    /// Threads for [`ScheduleExecutor::DeterministicParallel`]: 0 = the engine's compute pool plus the
    /// calling thread, 1 = every system on the calling thread, n = the calling thread plus a dedicated
    /// pool of n - 1 workers. A change takes effect on the next update.
    pub deterministic_threads: usize,
    /// `deterministic_threads` of the installed deterministic executors.
    applied_threads: usize,
    /// Plan handle and last ambiguity-checked build generation of each deterministic schedule.
    plans: HashMap<InternedScheduleLabel, (PlanHandle, u64)>,
    /// Schedules the deterministic executor refused, by label.
    rejected: HashMap<InternedScheduleLabel, DetRejection>,
    /// The dedicated pool for `deterministic_threads` > 1.
    pool: Option<Arc<TaskPool>>,
}

/// One unordered pair of systems whose access conflicts (ADR-16559).
///
/// System names are the short names, sorted so `a` <= `b`. `conflicts` names the components and
/// resources they both touch, one of them writing. An empty `conflicts` list with `exclusive`
/// means one system takes the whole world (`&mut World`), so there is no single component to name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetAmbiguousPair {
    /// The first system's short name.
    pub a: String,
    /// The second system's short name.
    pub b: String,
    /// True when the pair conflicts on the whole world rather than one component.
    pub exclusive: bool,
    /// Conflicting component and resource short names, sorted. Empty when `exclusive` is true.
    pub conflicts: Vec<String>,
}

/// A schedule [`ScheduleExecutor::DeterministicParallel`] refused; it runs single-threaded instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetRejection {
    /// The schedule label (`Debug` form).
    pub schedule: String,
    /// Why: `ambiguous` (see `pairs`) or `build_error: <message>`.
    pub reason: String,
    /// Ambiguous system pairs, sorted by system name.
    pub pairs: Vec<DetAmbiguousPair>,
}

/// One schedule running under [`ScheduleExecutor::DeterministicParallel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetScheduleReport {
    /// The schedule label (`Debug` form).
    pub schedule: String,
    /// Plan statistics of its latest run.
    pub status: DetStatus,
}

/// One system's work and wait on the latest deterministic run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetJobReport {
    /// The schedule label (`Debug` form).
    pub schedule: String,
    /// The system's short name.
    pub name: String,
    /// Time inside the system, in nanoseconds.
    pub work_ns: u64,
    /// Queue wait before the system started, in nanoseconds.
    pub wait_ns: u64,
    /// The job ran on a pool thread.
    pub pooled: bool,
}

impl Default for ScheduleExecutorSetting {
    fn default() -> Self {
        let mut setting = Self::new(ScheduleExecutor::resolved_default());
        // A stored 0 means the whole compute pool. The desktop cap is at least 1, including when
        // the resolved executor is single-threaded, so opting back in stays inside the cap.
        setting.deterministic_threads = ScheduleExecutor::desktop_deterministic_threads();
        setting
    }
}

impl ScheduleExecutorSetting {
    /// A setting that requests `requested`. Nothing is installed until the next update.
    #[must_use]
    pub fn new(requested: ScheduleExecutor) -> Self {
        Self {
            requested,
            // Every schedule is created with bevy's multi-threaded executor.
            applied: ScheduleExecutor::MultiThreaded,
            switched: HashSet::new(),
            switches: 0,
            deterministic_threads: 0,
            applied_threads: 0,
            plans: HashMap::new(),
            rejected: HashMap::new(),
            pool: None,
        }
    }

    /// The executor the schedules run on now (the last applied request).
    #[must_use]
    pub fn applied(&self) -> ScheduleExecutor {
        self.applied
    }

    /// How many times a changed request has been applied.
    #[must_use]
    pub fn switches(&self) -> u32 {
        self.switches
    }

    /// Number of schedules this setting installed its executor on.
    #[must_use]
    pub fn switched_schedules(&self) -> usize {
        self.switched.len()
    }

    /// `deterministic_threads` of the installed deterministic executors.
    #[must_use]
    pub fn applied_deterministic_threads(&self) -> usize {
        self.applied_threads
    }

    /// True while a request (executor kind or deterministic thread count) waits for the next update.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.requested != self.applied
            || (self.requested == ScheduleExecutor::DeterministicParallel
                && self.deterministic_threads != self.applied_threads)
    }

    /// The schedules running under the deterministic parallel executor, sorted by name.
    #[must_use]
    pub fn deterministic_schedules(&self) -> Vec<DetScheduleReport> {
        let mut out: Vec<_> = self
            .plans
            .iter()
            .map(|(label, (handle, _))| DetScheduleReport {
                schedule: format!("{label:?}"),
                status: det_parallel::lock(handle).status,
            })
            .collect();
        out.sort_by(|a, b| a.schedule.cmp(&b.schedule));
        out
    }

    /// Per-job times of the latest deterministic runs, schedules by name and jobs in execution order.
    ///
    /// Empty when the executor is not deterministic, or a schedule ran serially (run conditions,
    /// an unknown system, or stepping).
    #[must_use]
    pub fn deterministic_jobs(&self) -> Vec<DetJobReport> {
        let mut plans: Vec<_> = self
            .plans
            .iter()
            .map(|(label, (handle, _))| (format!("{label:?}"), handle))
            .collect();
        plans.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = Vec::new();
        for (schedule, handle) in plans {
            let shared = det_parallel::lock(handle);
            for job in &shared.jobs {
                let name = shared
                    .names
                    .get(job.index as usize)
                    .cloned()
                    .unwrap_or_else(|| format!("system-{}", job.index));
                out.push(DetJobReport {
                    schedule: schedule.clone(),
                    name,
                    work_ns: job.work_ns,
                    wait_ns: job.wait_ns,
                    pooled: job.pooled,
                });
            }
        }
        out
    }

    /// The schedules the deterministic parallel executor refused, sorted by name.
    #[must_use]
    pub fn deterministic_rejections(&self) -> Vec<DetRejection> {
        let mut out: Vec<_> = self.rejected.values().cloned().collect();
        out.sort_by(|a, b| a.schedule.cmp(&b.schedule));
        out
    }

    fn pool_choice(&mut self) -> PoolChoice {
        match self.deterministic_threads {
            0 => PoolChoice::Compute,
            1 => PoolChoice::Inline,
            n => {
                let wanted_workers = n - 1;
                // Reuse the compute pool when it already matches `n - 1` workers so the calling
                // thread plus the pool stay at `n` threads total without spawning a duplicate pool.
                if regia_core::tasks::sizes().is_some_and(|sizes| sizes.compute == wanted_workers) {
                    return PoolChoice::Compute;
                }
                let pool = self.pool.get_or_insert_with(|| {
                    Arc::new(regia_core::tasks::dedicated_pool(
                        wanted_workers,
                        "regia-det-schedule",
                    ))
                });
                PoolChoice::Dedicated(Arc::clone(pool))
            }
        }
    }
}

/// One ambiguous pair before component ids are turned into short names.
///
/// Resolving names needs `World::components`, which cannot be borrowed while `Schedules` is.
struct RawAmbiguousPair {
    a: String,
    b: String,
    exclusive: bool,
    ids: Vec<ComponentId>,
}

/// Ambiguous pairs of a built schedule, system names sorted, component ids not yet named.
fn collect_raw_pairs(schedule: &Schedule) -> Vec<RawAmbiguousPair> {
    let systems: HashMap<_, _> = schedule.systems_with_access().into_iter().flatten().collect();
    let name_of = |key| {
        systems.get(&key).map_or_else(
            || format!("{key:?}"),
            |s| s.system().name().shortname().to_string(),
        )
    };
    let mut pairs = Vec::new();
    for (a, b, ids) in schedule.graph().conflicting_systems().iter() {
        let (mut left, mut right) = (name_of(*a), name_of(*b));
        if left > right {
            std::mem::swap(&mut left, &mut right);
        }
        pairs.push(RawAmbiguousPair {
            a: left,
            b: right,
            exclusive: ids.is_empty(),
            ids: ids.to_vec(),
        });
    }
    pairs.sort_by(|x, y| x.a.cmp(&y.a).then(x.b.cmp(&y.b)));
    pairs
}

fn conflict_names(world: &World, ids: &[ComponentId]) -> Vec<String> {
    let mut conflicts: Vec<String> = ids
        .iter()
        .map(|id| {
            world
                .components()
                .get_name(*id)
                .map_or_else(|| format!("{id:?}"), |n| n.shortname().to_string())
        })
        .collect();
    conflicts.sort();
    conflicts.dedup();
    conflicts
}

fn resolve_pairs(world: &World, raw: Vec<RawAmbiguousPair>) -> Vec<DetAmbiguousPair> {
    raw.into_iter()
        .map(|pair| DetAmbiguousPair {
            conflicts: conflict_names(world, &pair.ids),
            a: pair.a,
            b: pair.b,
            exclusive: pair.exclusive,
        })
        .collect()
}

/// Ambiguous pairs of a built schedule, with the component or resource each pair shares.
fn ambiguous_pairs(world: &World, schedule: &Schedule) -> Vec<DetAmbiguousPair> {
    resolve_pairs(world, collect_raw_pairs(schedule))
}

/// Marker set configured on an already built schedule to force a rebuild, so a newly added
/// [`DetPlanPass`] runs. A schedule that was never built gets no marker: the set is one more graph
/// node, and bevy flattens sets with `swap_remove`, so it could move unordered systems away from the
/// order the single-threaded executor runs (the order `det_pin` lists record).
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
struct DetPlanRebuild;

/// Logs a refused schedule, then one line per ambiguous pair naming the shared data.
///
/// One line per pair keeps a long schedule (hundreds of pairs) from being cut to a single
/// truncated message.
fn log_rejection(rejection: &DetRejection) {
    tracing::error!(
        target: "regia_app",
        "deterministic_parallel refused schedule {} ({}, {} ambiguous pairs); it runs single-threaded. \
         Order each pair with .before/.after/.chain or move one into another set.",
        rejection.schedule,
        rejection.reason,
        rejection.pairs.len(),
    );
    for pair in &rejection.pairs {
        let shared = if pair.exclusive {
            "whole world".to_owned()
        } else {
            pair.conflicts.join(", ")
        };
        tracing::error!(
            target: "regia_app",
            "deterministic_parallel ambiguous pair on schedule {}: {} <-> {} ({})",
            rejection.schedule,
            pair.a,
            pair.b,
            shared,
        );
    }
}

/// Installs the deterministic executor on one schedule (removed from [`Schedules`] by the caller) and
/// builds it. Returns the plan handle with its checked generation, or the rejection.
fn install_deterministic(
    world: &mut World,
    schedule: &mut Schedule,
    pool: PoolChoice,
) -> Result<(PlanHandle, u64), DetRejection> {
    let handle = PlanHandle::default();
    schedule.remove_build_pass::<DetPlanPass>();
    schedule.add_build_pass(DetPlanPass::new(Arc::clone(&handle)));
    if !schedule.is_changed() {
        schedule.configure_sets(DetPlanRebuild);
    }
    schedule.set_executor(DeterministicParallelExecutor::new(Arc::clone(&handle), pool));
    let schedule_name = format!("{:?}", schedule.label());
    let refuse = |schedule: &mut Schedule, reason: String, pairs| {
        schedule.remove_build_pass::<DetPlanPass>();
        schedule.set_executor(SingleThreadedExecutor::new());
        DetRejection {
            schedule: schedule_name.clone(),
            reason,
            pairs,
        }
    };
    if let Err(error) = schedule.initialize(world) {
        return Err(refuse(schedule, format!("build_error: {error:?}"), Vec::new()));
    }
    let pairs = ambiguous_pairs(world, schedule);
    if !pairs.is_empty() {
        return Err(refuse(schedule, "ambiguous".to_owned(), pairs));
    }
    let generation = det_parallel::lock(&handle).generation;
    Ok((handle, generation))
}

/// Re-checks deterministic schedules rebuilt since their last check (systems added at run time) and
/// refuses the ones that gained ambiguous pairs. Returns how many were refused.
fn recheck_deterministic(world: &mut World) -> usize {
    world.resource_scope(|world, mut setting: Mut<ScheduleExecutorSetting>| {
        // Component names need `world.components()`, which cannot be borrowed while `Schedules` is.
        let mut pending = Vec::new();
        {
            let Some(mut schedules) = world.get_resource_mut::<Schedules>() else {
                return 0;
            };
            for (label, (handle, checked)) in &mut setting.plans {
                let generation = det_parallel::lock(handle).generation;
                if generation == *checked {
                    continue;
                }
                *checked = generation;
                let Some(schedule) = schedules.get_mut(*label) else {
                    continue;
                };
                let raw = collect_raw_pairs(schedule);
                if raw.is_empty() {
                    continue;
                }
                schedule.remove_build_pass::<DetPlanPass>();
                schedule.set_executor(SingleThreadedExecutor::new());
                pending.push((*label, format!("{label:?}"), raw));
            }
        }
        let count = pending.len();
        for (label, schedule_name, raw) in pending {
            let rejection = DetRejection {
                schedule: schedule_name,
                reason: "ambiguous".to_owned(),
                pairs: resolve_pairs(world, raw),
            };
            log_rejection(&rejection);
            setting.plans.remove(&label);
            setting.rejected.insert(label, rejection);
        }
        count
    })
}

/// Installs the requested executor on every schedule that needs it; called by
/// [`crate::App::update`] before the frame's first schedule (no schedule is running then).
/// Returns how many schedules got a new executor.
pub(crate) fn apply_schedule_executor(world: &mut World) -> usize {
    let Some(setting) = world.get_resource::<ScheduleExecutorSetting>() else {
        return 0;
    };
    let requested = setting.requested;
    let deterministic = requested == ScheduleExecutor::DeterministicParallel;
    let changed = requested != setting.applied
        || (deterministic && setting.deterministic_threads != setting.applied_threads);
    if deterministic && !changed && !setting.plans.is_empty() {
        recheck_deterministic(world);
    }
    let Some(setting) = world.get_resource::<ScheduleExecutorSetting>() else {
        return 0;
    };
    // An explicit multi-threaded request that matches the executor every schedule is created
    // with, and that was never switched, is one resource read a frame.
    if !changed && requested == ScheduleExecutor::MultiThreaded && setting.switched.is_empty() {
        return 0;
    }
    let schedule_count = world.get_resource::<Schedules>().map_or(0, |s| s.iter().count());
    // Cheap skip when every schedule is covered. A count comparison is not enough: a schedule
    // removed and another added in the same frame keeps the count equal while the new label was
    // never switched, and it kept the creation executor under a single-threaded request
    // (ADR-5789).
    if !changed && setting.switched.len() == schedule_count {
        let all_covered = world.get_resource::<Schedules>().is_none_or(|s| {
            s.iter()
                .all(|(_, schedule)| setting.switched.contains(&schedule.label()))
        });
        if all_covered {
            return 0;
        }
    }
    let _span = tracing::info_span!("apply_schedule_executor").entered();
    world.resource_scope(|world, mut setting: Mut<ScheduleExecutorSetting>| {
        let Some(mut schedules) = world.get_resource_mut::<Schedules>() else {
            return 0;
        };
        if changed {
            setting.switched.clear();
            setting.plans.clear();
            setting.rejected.clear();
            if setting.deterministic_threads != setting.applied_threads || !deterministic {
                setting.pool = None;
            }
        }
        let mut installed = 0;
        let mut deterministic_labels = Vec::new();
        for (_, schedule) in schedules.iter_mut() {
            let label = schedule.label();
            if !changed && setting.switched.contains(&label) {
                continue;
            }
            if !deterministic {
                schedule.remove_build_pass::<DetPlanPass>();
            }
            match requested {
                ScheduleExecutor::MultiThreaded => {
                    schedule.set_executor(MultiThreadedExecutor::new());
                }
                ScheduleExecutor::SingleThreaded => {
                    schedule.set_executor(SingleThreadedExecutor::new());
                }
                // Needs the world to build the schedule; installed below, out of `Schedules`.
                ScheduleExecutor::DeterministicParallel => deterministic_labels.push(label),
            }
            setting.switched.insert(label);
            installed += 1;
        }
        // Drop labels of removed schedules, so the count stays truthful and the fast skip above
        // keeps matching after a swap.
        let live: Vec<_> = schedules.iter().map(|(_, s)| s.label()).collect();
        setting.switched.retain(|label| live.contains(label));
        setting.plans.retain(|label, _| live.contains(label));
        setting.rejected.retain(|label, _| live.contains(label));
        // `schedules` is not used past this point, so `world` is free for `schedule_scope`.
        for label in deterministic_labels {
            let pool = setting.pool_choice();
            match world.schedule_scope(label, |world, schedule| {
                install_deterministic(world, schedule, pool)
            }) {
                Ok(plan) => {
                    setting.plans.insert(label, plan);
                }
                Err(rejection) => {
                    log_rejection(&rejection);
                    setting.rejected.insert(label, rejection);
                }
            }
        }
        if changed {
            setting.applied = requested;
            setting.applied_threads = setting.deterministic_threads;
            setting.switches += 1;
            tracing::info!(
                target: "regia_app",
                "schedule executor: {} on {installed} schedules",
                requested.as_str()
            );
        }
        installed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-16525: deterministic parallel on desktop, single-threaded on Android. iOS is covered by
    /// [`ScheduleExecutor::platform_default`], not by `default_for`.
    #[test]
    fn desktop_defaults_to_deterministic_parallel_and_phones_stay_serial() {
        assert_eq!(
            ScheduleExecutor::default_for(true),
            ScheduleExecutor::SingleThreaded
        );
        assert_eq!(
            ScheduleExecutor::default_for(false),
            ScheduleExecutor::DeterministicParallel
        );
        let compile_time = if cfg!(any(target_os = "android", target_os = "ios")) {
            ScheduleExecutor::SingleThreaded
        } else {
            ScheduleExecutor::DeterministicParallel
        };
        assert_eq!(ScheduleExecutor::platform_default(), compile_time);
        assert_eq!(
            ScheduleExecutor::resolve_platform(None, false, false),
            ScheduleExecutor::DeterministicParallel
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(None, true, false),
            ScheduleExecutor::SingleThreaded
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(None, false, true),
            ScheduleExecutor::SingleThreaded
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(Some("single_threaded"), false, false),
            ScheduleExecutor::SingleThreaded
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(Some("DETERMINISTIC_PARALLEL"), true, true),
            ScheduleExecutor::DeterministicParallel
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(Some("multi_threaded"), true, true),
            ScheduleExecutor::MultiThreaded
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(Some("  default  "), true, false),
            ScheduleExecutor::SingleThreaded
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(Some(""), false, false),
            ScheduleExecutor::DeterministicParallel
        );
        assert_eq!(
            ScheduleExecutor::resolve_platform(Some("not-an-executor"), false, false),
            ScheduleExecutor::DeterministicParallel
        );
        let threads = ScheduleExecutor::desktop_deterministic_threads();
        assert!((1..=4).contains(&threads), "{threads}");
        assert!(super::deck_product_name("Jupiter"));
        assert!(super::deck_product_name(" galileo "));
        assert!(super::deck_product_name("Valve Steam Deck"));
        assert!(!super::deck_product_name("MS-7E26"));
        assert!(!super::deck_product_name(""));
    }

    #[test]
    fn names_round_trip() {
        for kind in [
            ScheduleExecutor::MultiThreaded,
            ScheduleExecutor::SingleThreaded,
            ScheduleExecutor::DeterministicParallel,
        ] {
            assert_eq!(ScheduleExecutor::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ScheduleExecutor::parse("parallel"), None);
    }

    use crate::prelude::*;
    use regia_ecs::ecs::schedule::ScheduleLabel;
    use std::sync::{Arc, Mutex};

    #[derive(ScheduleLabel, Debug, Clone, PartialEq, Eq, Hash)]
    struct LateSchedule;

    #[derive(ScheduleLabel, Debug, Clone, PartialEq, Eq, Hash)]
    struct SwappedSchedule;

    fn setting(app: &App) -> &ScheduleExecutorSetting {
        app.world().resource::<ScheduleExecutorSetting>()
    }

    #[test]
    fn the_multi_threaded_request_leaves_every_schedule_alone() {
        let mut app = App::new();
        app.set_schedule_executor(ScheduleExecutor::MultiThreaded);
        app.add_systems(Update, || {});
        app.update();
        app.update();
        assert_eq!(setting(&app).switched_schedules(), 0);
        assert_eq!(setting(&app).switches(), 0);
        assert_eq!(setting(&app).applied(), ScheduleExecutor::MultiThreaded);
    }

    #[test]
    fn single_threaded_runs_the_systems_on_the_updating_thread() {
        let seen: Arc<Mutex<Vec<std::thread::ThreadId>>> = Arc::default();
        let mut app = App::new();
        app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
        for _ in 0..4 {
            let seen = seen.clone();
            app.add_systems(Update, move || {
                if let Ok(mut s) = seen.lock() {
                    s.push(std::thread::current().id());
                }
            });
        }
        app.update();
        let me = std::thread::current().id();
        let seen = seen.lock().map(|s| s.clone()).unwrap_or_default();
        assert_eq!(seen.len(), 4);
        assert!(
            seen.iter().all(|t| *t == me),
            "every system on the main thread: {seen:?}"
        );
        assert_eq!(setting(&app).applied(), ScheduleExecutor::SingleThreaded);
        assert_eq!(setting(&app).switches(), 1);
    }

    /// A `!Send` marker. `PhantomData<*mut u8>` keeps it off the compute pool.
    struct CallerPin {
        thread: Option<std::thread::ThreadId>,
        _unsend: std::marker::PhantomData<*mut u8>,
    }

    fn note_caller(mut pin: NonSendMut<CallerPin>) {
        pin.thread = Some(std::thread::current().id());
    }

    /// A new app applies [`ScheduleExecutor::resolved_default`]. A `NonSend` system stays on the
    /// updating thread under every executor, including deterministic parallel.
    #[test]
    fn a_default_app_applies_the_resolved_executor_and_pins_nonsend() {
        let mut app = App::new();
        app.world_mut().insert_non_send(CallerPin {
            thread: None,
            _unsend: std::marker::PhantomData,
        });
        app.add_systems(Update, note_caller);
        app.update();
        app.update();
        let me = std::thread::current().id();
        let ran_on = app.world().get_non_send::<CallerPin>().and_then(|pin| pin.thread);
        assert_eq!(
            ran_on,
            Some(me),
            "the NonSend system stays on the updating thread"
        );
        let resolved = ScheduleExecutor::resolved_default();
        assert_eq!(setting(&app).applied(), resolved);
        assert_eq!(
            setting(&app).deterministic_threads,
            ScheduleExecutor::desktop_deterministic_threads()
        );
        if resolved == ScheduleExecutor::MultiThreaded {
            assert_eq!(setting(&app).switches(), 0);
        } else {
            assert_eq!(setting(&app).switches(), 1, "installed once, on the first frame");
        }
        if resolved == ScheduleExecutor::DeterministicParallel {
            assert_eq!(
                setting(&app).applied_deterministic_threads(),
                ScheduleExecutor::desktop_deterministic_threads()
            );
        }
    }

    /// A test that installs the multi-threaded executor and requests it keeps it (ADR-10791: the
    /// physics and determinism-matrix executor comparisons rely on this).
    #[test]
    fn a_multi_threaded_request_keeps_an_installed_multi_threaded_executor() {
        let mut app = App::new();
        app.set_schedule_executor(ScheduleExecutor::MultiThreaded);
        {
            let mut schedules = app.world_mut().resource_mut::<Schedules>();
            for (_, schedule) in schedules.iter_mut() {
                schedule.set_executor(MultiThreadedExecutor::new());
            }
        }
        app.add_systems(Update, || {});
        app.update();
        app.update();
        assert_eq!(setting(&app).switched_schedules(), 0);
        assert_eq!(setting(&app).applied(), ScheduleExecutor::MultiThreaded);
    }

    #[test]
    fn a_schedule_added_later_gets_the_executor_and_a_switch_back_reaches_all() {
        let mut app = App::new();
        app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
        app.update();
        let before = setting(&app).switched_schedules();
        assert!(before > 5, "the standard schedules: {before}");
        app.world_mut()
            .resource_mut::<Schedules>()
            .insert(Schedule::new(LateSchedule));
        app.update();
        assert_eq!(setting(&app).switched_schedules(), before + 1);
        // The late schedule is installed without counting a new switch.
        assert_eq!(setting(&app).switches(), 1);
        app.set_schedule_executor(ScheduleExecutor::MultiThreaded);
        app.update();
        assert_eq!(setting(&app).switched_schedules(), before + 1);
        assert_eq!(setting(&app).switches(), 2);
        assert_eq!(setting(&app).applied(), ScheduleExecutor::MultiThreaded);
    }

    /// The skip check compared the switched count with the schedule count. A schedule
    /// removed and another added in the same frame keeps the counts equal, so the new label was
    /// never switched and kept the creation (multi-threaded) executor under a single-threaded
    /// request. Only performance is affected, but the request must reach every schedule.
    #[test]
    fn a_schedule_swap_still_gets_the_requested_executor() {
        let seen: Arc<Mutex<Option<std::thread::ThreadId>>> = Arc::default();
        let mut app = App::new();
        app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
        app.update();
        // Cover a custom schedule, then swap it for another between two updates: the counts stay
        // equal while the new label was never switched. The swap brings the observing system, and
        // the next update must install the requested executor on the new label.
        app.world_mut()
            .resource_mut::<Schedules>()
            .insert(Schedule::new(LateSchedule));
        app.update();
        {
            let mut schedules = app.world_mut().resource_mut::<Schedules>();
            schedules.remove(LateSchedule);
            let mut schedule = Schedule::new(SwappedSchedule);
            let seen = Arc::clone(&seen);
            schedule.add_systems(move || {
                if let Ok(mut s) = seen.lock() {
                    *s = Some(std::thread::current().id());
                }
            });
            schedules.insert(schedule);
        }
        app.update();
        app.world_mut().run_schedule(SwappedSchedule);
        let me = std::thread::current().id();
        let ran_on = seen.lock().map(|s| *s).unwrap_or_default();
        assert_eq!(
            ran_on,
            Some(me),
            "the swapped-in schedule must run on the updating thread under SingleThreaded"
        );
    }
}
