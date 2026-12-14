// SPDX-License-Identifier: MPL-2.0
//! The single/threaded artifact choice and the startup state machine (spec 141 § 2.1, § 4).
//!
//! The loader probes the page **before** it instantiates a module: cross-origin isolation, a constructible
//! shared `WebAssembly.Memory`, and `Worker`. [`select_variant`] is the rule; the generated loader
//! ([`crate::resources::LOADER_PROBE`]) evaluates the same three booleans so the client downloads one wasm
//! variant only. Once the threaded module runs it re-checks the capabilities and starts its workers; a
//! failed worker bootstrap tears the threaded instance down and starts single exactly once
//! ([`Startup`]). Game initialization happens only after the variant is committed, so a fallback never
//! initializes the game twice.

use serde::{Deserialize, Serialize};

/// The most workers the threaded artifact starts (spec 141 § 4).
pub const MAX_WORKERS: u32 = 4;

/// One of the two independent wasm artifacts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Variant {
    /// No atomics, no shared memory; jobs run cooperatively on the browser loop.
    Single,
    /// Atomics, bulk memory and shared linear memory; jobs run on Web Workers.
    Threaded,
}

impl Variant {
    /// The artifact directory name inside a web package (`single/`, `threaded/`).
    pub fn dir(self) -> &'static str {
        match self {
            Variant::Single => "single",
            Variant::Threaded => "threaded",
        }
    }
}

/// What the page reported before instantiation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    /// `self.crossOriginIsolated` (COOP `same-origin` + COEP `require-corp` on the entry response).
    pub cross_origin_isolated: bool,
    /// A shared `WebAssembly.Memory` could be constructed and its buffer is a `SharedArrayBuffer`.
    pub shared_memory: bool,
    /// `Worker` is a constructor on the page.
    pub workers: bool,
    /// `navigator.hardwareConcurrency` as the page reported it (`None` when absent).
    pub hardware_concurrency: Option<f64>,
}

/// Why the single artifact was chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    /// The page is not cross-origin isolated (COOP/COEP headers absent or wrong).
    NotIsolated,
    /// Isolated, but shared memory could not be constructed (blocked by policy or the browser).
    SharedMemoryBlocked,
    /// No `Worker` constructor.
    WorkersUnavailable,
    /// The threaded instance started, but a worker failed to bootstrap.
    WorkerBootstrapFailed,
}

impl FallbackReason {
    /// The stable lowercase code (`docs/specs/23-agent-native.md` error-code rules).
    pub fn code(self) -> &'static str {
        match self {
            FallbackReason::NotIsolated => "web_threads_not_isolated",
            FallbackReason::SharedMemoryBlocked => "web_threads_shared_memory_blocked",
            FallbackReason::WorkersUnavailable => "web_threads_workers_unavailable",
            FallbackReason::WorkerBootstrapFailed => "web_threads_worker_bootstrap_failed",
        }
    }
}

/// Every fallback code, for the agent page's code table.
pub const FALLBACK_CODES: [&str; 4] = [
    "web_threads_not_isolated",
    "web_threads_shared_memory_blocked",
    "web_threads_workers_unavailable",
    "web_threads_worker_bootstrap_failed",
];

/// The pre-instantiation rule: threaded only when all three capabilities hold.
pub fn select_variant(caps: &Capabilities) -> Result<Variant, FallbackReason> {
    if !caps.cross_origin_isolated {
        Err(FallbackReason::NotIsolated)
    } else if !caps.shared_memory {
        Err(FallbackReason::SharedMemoryBlocked)
    } else if !caps.workers {
        Err(FallbackReason::WorkersUnavailable)
    } else {
        Ok(Variant::Threaded)
    }
}

/// `min(4, max(1, hardwareConcurrency - 1))`; an absent, non-finite, fractional or non-positive value uses one.
pub fn worker_count(hardware_concurrency: Option<f64>) -> u32 {
    match hardware_concurrency {
        Some(n) if n.is_finite() && n >= 1.0 && n.fract() == 0.0 => {
            // `n` is a whole number >= 1 here; clamp before the cast so huge values cannot wrap.
            let n = n.min(f64::from(u32::MAX)) as u32;
            n.saturating_sub(1).clamp(1, MAX_WORKERS)
        }
        _ => 1,
    }
}

/// Where startup is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The threaded instance is starting its workers; the game is not initialized.
    StartingWorkers,
    /// The threaded instance failed and must be torn down before single starts.
    TearingDownThreaded,
    /// The variant is committed; the game may initialize (once).
    Committed(Variant),
}

/// Refusals of the startup state machine (each is a loader bug, never a silent retry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupError {
    /// The game was asked to initialize before the variant was committed.
    NotCommitted,
    /// The game was asked to initialize a second time.
    AlreadyInitialized,
    /// A worker failure arrived after the variant was committed (ignored by the caller; no second fallback).
    LateWorkerFailure,
    /// The threaded teardown was reported when no teardown was pending.
    NoTeardownPending,
}

/// The startup state machine: probe → (threaded workers → ready | failure → teardown → single) → game init.
///
/// Counters make "single exactly once" and "no duplicated game initialization" checkable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Startup {
    phase: Phase,
    reason: Option<FallbackReason>,
    workers: u32,
    single_selected: u32,
    threaded_torn_down: u32,
    game_inits: u32,
}

impl Startup {
    /// Begin from the page's capabilities.
    pub fn new(caps: &Capabilities) -> Self {
        let mut s = Startup {
            phase: Phase::StartingWorkers,
            reason: None,
            workers: 0,
            single_selected: 0,
            threaded_torn_down: 0,
            game_inits: 0,
        };
        match select_variant(caps) {
            Ok(_) => s.workers = worker_count(caps.hardware_concurrency),
            Err(reason) => s.commit_single(reason),
        }
        s
    }

    /// The single artifact's own startup: committed to single for `reason` (the loader chose it before
    /// instantiation, or after the threaded instance was torn down).
    pub fn single(reason: FallbackReason) -> Self {
        let mut s = Startup {
            phase: Phase::StartingWorkers,
            reason: None,
            workers: 0,
            single_selected: 0,
            threaded_torn_down: 0,
            game_inits: 0,
        };
        s.commit_single(reason);
        s
    }

    fn commit_single(&mut self, reason: FallbackReason) {
        self.reason = Some(reason);
        self.single_selected += 1;
        self.phase = Phase::Committed(Variant::Single);
    }

    /// Every worker posted its ready message: the threaded variant is committed.
    pub fn workers_ready(&mut self) -> Phase {
        if self.phase == Phase::StartingWorkers {
            self.phase = Phase::Committed(Variant::Threaded);
        }
        self.phase
    }

    /// A worker failed to bootstrap. Before commit this asks for the threaded teardown; after commit it is
    /// refused (the game is already running on the threaded instance and never falls back mid-game).
    pub fn worker_failed(&mut self) -> Result<Phase, StartupError> {
        match self.phase {
            Phase::StartingWorkers => {
                self.phase = Phase::TearingDownThreaded;
                Ok(self.phase)
            }
            // A second failure report from another worker during the same teardown changes nothing.
            Phase::TearingDownThreaded => Ok(self.phase),
            Phase::Committed(_) => Err(StartupError::LateWorkerFailure),
        }
    }

    /// The threaded instance terminated its workers and dropped its memory: single starts now.
    pub fn threaded_torn_down(&mut self) -> Result<Phase, StartupError> {
        if self.phase != Phase::TearingDownThreaded {
            return Err(StartupError::NoTeardownPending);
        }
        self.threaded_torn_down += 1;
        self.commit_single(FallbackReason::WorkerBootstrapFailed);
        Ok(self.phase)
    }

    /// The game initializes on the committed variant; refused before commit and the second time.
    pub fn init_game(&mut self) -> Result<Variant, StartupError> {
        let Phase::Committed(v) = self.phase else {
            return Err(StartupError::NotCommitted);
        };
        if self.game_inits > 0 {
            return Err(StartupError::AlreadyInitialized);
        }
        self.game_inits += 1;
        Ok(v)
    }

    /// The current phase.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Why single was chosen, if it was.
    pub fn reason(&self) -> Option<FallbackReason> {
        self.reason
    }

    /// Workers the threaded instance starts (0 when single was chosen before instantiation).
    pub fn workers(&self) -> u32 {
        self.workers
    }

    /// How many times single was selected (0 or 1).
    pub fn single_selected(&self) -> u32 {
        self.single_selected
    }

    /// How many threaded instances were torn down (0 or 1).
    pub fn threaded_teardowns(&self) -> u32 {
        self.threaded_torn_down
    }

    /// How many times the game initialized (0 or 1).
    pub fn game_inits(&self) -> u32 {
        self.game_inits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated(hc: Option<f64>) -> Capabilities {
        Capabilities {
            cross_origin_isolated: true,
            shared_memory: true,
            workers: true,
            hardware_concurrency: hc,
        }
    }

    #[test]
    fn worker_count_follows_the_spec_formula() {
        assert_eq!(worker_count(None), 1);
        assert_eq!(worker_count(Some(f64::NAN)), 1);
        assert_eq!(worker_count(Some(f64::INFINITY)), 1);
        assert_eq!(worker_count(Some(0.0)), 1);
        assert_eq!(worker_count(Some(-3.0)), 1);
        assert_eq!(worker_count(Some(2.5)), 1);
        assert_eq!(worker_count(Some(1.0)), 1);
        assert_eq!(worker_count(Some(2.0)), 1);
        assert_eq!(worker_count(Some(3.0)), 2);
        assert_eq!(worker_count(Some(5.0)), 4);
        assert_eq!(worker_count(Some(64.0)), 4);
        assert_eq!(worker_count(Some(1e300)), 4);
    }

    #[test]
    fn each_missing_capability_selects_single_with_its_reason() {
        let mut c = isolated(Some(8.0));
        assert_eq!(select_variant(&c), Ok(Variant::Threaded));
        c.workers = false;
        assert_eq!(select_variant(&c), Err(FallbackReason::WorkersUnavailable));
        c.shared_memory = false;
        assert_eq!(select_variant(&c), Err(FallbackReason::SharedMemoryBlocked));
        c.cross_origin_isolated = false;
        assert_eq!(select_variant(&c), Err(FallbackReason::NotIsolated));
    }

    #[test]
    fn codes_are_lowercase_and_listed() {
        for r in [
            FallbackReason::NotIsolated,
            FallbackReason::SharedMemoryBlocked,
            FallbackReason::WorkersUnavailable,
            FallbackReason::WorkerBootstrapFailed,
        ] {
            let code = r.code();
            assert!(FALLBACK_CODES.contains(&code), "{code}");
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
    }

    #[test]
    fn worker_failure_tears_down_then_selects_single_once_and_inits_once() {
        let mut s = Startup::new(&isolated(Some(4.0)));
        assert_eq!(s.phase(), Phase::StartingWorkers);
        assert_eq!(s.workers(), 3);
        assert_eq!(s.init_game(), Err(StartupError::NotCommitted));
        assert_eq!(s.worker_failed(), Ok(Phase::TearingDownThreaded));
        // A second worker's failure during the same teardown is absorbed.
        assert_eq!(s.worker_failed(), Ok(Phase::TearingDownThreaded));
        assert_eq!(s.init_game(), Err(StartupError::NotCommitted));
        // Late "ready" from a surviving worker cannot resurrect the threaded instance.
        assert_eq!(s.workers_ready(), Phase::TearingDownThreaded);
        assert_eq!(s.threaded_torn_down(), Ok(Phase::Committed(Variant::Single)));
        assert_eq!(s.threaded_torn_down(), Err(StartupError::NoTeardownPending));
        assert_eq!(s.init_game(), Ok(Variant::Single));
        assert_eq!(s.init_game(), Err(StartupError::AlreadyInitialized));
        assert_eq!(s.worker_failed(), Err(StartupError::LateWorkerFailure));
        assert_eq!(
            (s.single_selected(), s.threaded_teardowns(), s.game_inits()),
            (1, 1, 1)
        );
        assert_eq!(s.reason(), Some(FallbackReason::WorkerBootstrapFailed));
    }

    #[test]
    fn ready_workers_commit_threaded_and_a_late_failure_is_refused() {
        let mut s = Startup::new(&isolated(None));
        assert_eq!(s.workers(), 1);
        assert_eq!(s.workers_ready(), Phase::Committed(Variant::Threaded));
        assert_eq!(s.worker_failed(), Err(StartupError::LateWorkerFailure));
        assert_eq!(s.init_game(), Ok(Variant::Threaded));
        assert_eq!(
            (s.single_selected(), s.threaded_teardowns(), s.game_inits()),
            (0, 0, 1)
        );
    }

    #[test]
    fn the_single_artifact_starts_committed() {
        let mut s = Startup::single(FallbackReason::SharedMemoryBlocked);
        assert_eq!(s.phase(), Phase::Committed(Variant::Single));
        assert_eq!(s.init_game(), Ok(Variant::Single));
        assert_eq!(s.single_selected(), 1);
    }

    #[test]
    fn no_headers_commits_single_before_any_instance() {
        let mut c = isolated(Some(8.0));
        c.cross_origin_isolated = false;
        let mut s = Startup::new(&c);
        assert_eq!(s.phase(), Phase::Committed(Variant::Single));
        assert_eq!(s.workers(), 0);
        assert_eq!(s.worker_failed(), Err(StartupError::LateWorkerFailure));
        assert_eq!(s.threaded_torn_down(), Err(StartupError::NoTeardownPending));
        assert_eq!(s.init_game(), Ok(Variant::Single));
        assert_eq!(
            (s.single_selected(), s.threaded_teardowns(), s.game_inits()),
            (1, 0, 1)
        );
    }
}
