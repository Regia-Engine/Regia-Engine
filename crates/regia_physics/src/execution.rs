// SPDX-License-Identifier: MPL-2.0
//! How the 3D step executes (ADR-16071): the core mode, the worker count and the batch sizes that go
//! to the workers, plus where the last step spent its time.
//!
//! None of these settings is simulation state. On one binary a step gives the same bodies, events and
//! [`PhysicsWorld::state_digest`](crate::PhysicsWorld::state_digest) in either mode at any worker count.

use regia_phys_core::{ExecConfig, MIN_PARALLEL_COLLISIONS, MIN_PARALLEL_CONTACTS, Mode};

/// Most workers a step uses.
pub const MAX_STEP_WORKERS: usize = regia_phys_core::solver::tasks::MAX_WORKERS;

/// Most workers an automatic worker count ([`PhysicsExecution::workers`] 0) resolves to. The
/// thresholds were measured with eight workers; past that, one step of a few thousand contacts
/// has too little work per worker to gain more.
pub const AUTO_STEP_WORKERS: usize = 8;

/// Whether this build refuses [`PhysicsMode::Fast`] and worker threads: lockstep peers step in
/// [`PhysicsMode::Strict`] on one thread.
pub const LOCKSTEP_REFUSES_FAST_MODE: bool = cfg!(feature = "physics-cross-platform-determinism");

/// The arithmetic profile of the step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PhysicsMode {
    /// One thread, floating-point environment guarded, bit-identical on every target: required for
    /// lockstep. The default.
    #[default]
    Strict,
    /// May use worker threads and wider vectors. Bit-identical to `Strict` on the same binary; not
    /// promised across targets.
    Fast,
}

impl PhysicsMode {
    /// The mode's name in settings and the agent protocol.
    pub fn name(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Fast => "fast",
        }
    }

    /// The mode called `name`, the reverse of [`PhysicsMode::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "strict" => Some(Self::Strict),
            "fast" => Some(Self::Fast),
            _ => None,
        }
    }
}

/// How the step executes. Set it as [`PhysicsSettings::execution`](crate::PhysicsSettings::execution).
///
/// The legacy `rapier` backend ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicsExecution {
    /// The arithmetic profile. Lockstep builds ([`LOCKSTEP_REFUSES_FAST_MODE`]) always step in
    /// [`PhysicsMode::Strict`].
    pub mode: PhysicsMode,
    /// Worker threads of a [`PhysicsMode::Fast`] step, the calling thread included. 0 (the default)
    /// picks the compute pool's size up to [`AUTO_STEP_WORKERS`] on desktop and 1 on phones and
    /// tablets. [`PhysicsMode::Strict`] always uses 1. Needs the crate's `parallel` feature.
    pub workers: usize,
    /// Fewest awake contacts for which contact updates go to the workers; smaller steps run them
    /// inline.
    pub min_parallel_collisions: usize,
    /// Fewest solver contacts for which the solver goes to the workers; smaller steps solve inline.
    pub min_parallel_contacts: usize,
}

impl Default for PhysicsExecution {
    fn default() -> Self {
        Self {
            mode: PhysicsMode::Strict,
            workers: 0,
            min_parallel_collisions: MIN_PARALLEL_COLLISIONS,
            min_parallel_contacts: MIN_PARALLEL_CONTACTS,
        }
    }
}

/// Hands the engine's compute pool ([`crate::ComputeExecutor`]) to the physics core as the
/// executor its `Fast` steps split work on. The core links no task runtime of its own, so a
/// lockstep closure that depends on it stays free of `bevy_*` crates. Idempotent; a no-op without
/// the `parallel` feature, where `Fast` steps run on the calling thread.
pub(crate) fn register_step_executor() {
    #[cfg(feature = "parallel")]
    {
        // `false` means an executor is already registered: this one, or a host's own.
        let _first = regia_phys_core::set_default_executor(&crate::query_batch::ComputeExecutor);
    }
}

impl PhysicsExecution {
    /// What these settings resolve to in this build: the mode after the lockstep rule, and the most
    /// workers a step asks for (a step never uses more than the compute pool has).
    pub fn resolved(self) -> Self {
        let mode = if LOCKSTEP_REFUSES_FAST_MODE {
            PhysicsMode::Strict
        } else {
            self.mode
        };
        let workers = match (mode, self.workers) {
            _ if cfg!(not(feature = "parallel")) => 1,
            (PhysicsMode::Strict, _) => 1,
            (PhysicsMode::Fast, 0) if cfg!(any(target_os = "android", target_os = "ios")) => 1,
            (PhysicsMode::Fast, 0) => AUTO_STEP_WORKERS,
            (PhysicsMode::Fast, n) => n.min(MAX_STEP_WORKERS),
        };
        Self {
            mode,
            workers,
            ..self
        }
    }

    /// The core mode and execution settings of one step.
    #[cfg_attr(any(not(feature = "phys_v2"), feature = "rapier"), allow(dead_code))]
    pub(crate) fn core(self, current: ExecConfig) -> (Mode, ExecConfig) {
        let resolved = self.resolved();
        let mode = match resolved.mode {
            PhysicsMode::Strict => Mode::Strict,
            PhysicsMode::Fast => Mode::Fast,
        };
        let exec = ExecConfig {
            worker_count: resolved.workers,
            min_parallel_collisions: resolved.min_parallel_collisions,
            min_parallel_contacts: resolved.min_parallel_contacts,
            ..current
        };
        (mode, exec)
    }
}

/// Wall time of each part of the last step, in milliseconds. Diagnostics only. All zero before the
/// first step; on the legacy `rapier` backend only `write_back_ms` is filled.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PhysicsStepTimes {
    /// Component changes, joints and hooks handed to the core before it steps.
    pub sync_ms: f64,
    /// Pair search, contact creation and removal.
    pub broadphase_ms: f64,
    /// Contact updates (terrain, mesh and hull collision).
    pub narrowphase_ms: f64,
    /// Constraint solver.
    pub solver_ms: f64,
    /// Final poses, continuous collision, sleeping and joint projection.
    pub finalize_ms: f64,
    /// Sensor overlaps and physics events.
    pub events_ms: f64,
    /// Poses and velocities copied to the components.
    pub write_back_ms: f64,
}

/// Nanoseconds since the first call: the clock the core reads between its stages.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
pub(crate) fn stage_clock() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    u64::try_from(START.get_or_init(std::time::Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_is_the_default_and_single_threaded() {
        let resolved = PhysicsExecution {
            workers: 8,
            ..PhysicsExecution::default()
        }
        .resolved();
        assert_eq!(resolved.mode, PhysicsMode::Strict);
        assert_eq!(resolved.workers, 1);
    }

    #[test]
    fn fast_resolves_workers_unless_the_build_is_lockstep() {
        let fast = |workers| {
            PhysicsExecution {
                mode: PhysicsMode::Fast,
                workers,
                ..PhysicsExecution::default()
            }
            .resolved()
        };
        if LOCKSTEP_REFUSES_FAST_MODE {
            assert_eq!(fast(4).mode, PhysicsMode::Strict);
            assert_eq!(fast(4).workers, 1);
        } else {
            assert_eq!(fast(4).mode, PhysicsMode::Fast);
            let parallel = cfg!(feature = "parallel");
            assert_eq!(fast(4).workers, if parallel { 4 } else { 1 });
            assert_eq!(fast(1000).workers, if parallel { MAX_STEP_WORKERS } else { 1 });
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            assert_eq!(fast(0).workers, if parallel { AUTO_STEP_WORKERS } else { 1 });
        }
    }

    #[test]
    fn mode_names_round_trip() {
        for mode in [PhysicsMode::Strict, PhysicsMode::Fast] {
            assert_eq!(PhysicsMode::from_name(mode.name()), Some(mode));
        }
        assert_eq!(PhysicsMode::from_name("quick"), None);
    }
}
