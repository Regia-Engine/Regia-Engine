// SPDX-License-Identifier: MPL-2.0
//! `regia_web_jobs`: the browser games' worker-job seam (`docs/specs/141-web-games.md` § 4, plan W07,
//! ADR-11413).
//!
//! A browser game ships two wasm artifacts (§ 2.1): `single` (no atomics, no shared memory) and `threaded`
//! (atomics, bulk memory, shared linear memory with a 512 MiB maximum). Both run the same game and the same
//! jobs; only the executor differs:
//!
//! - [`jobs`]: the platform-free core. A [`jobs::JobQueue`] on the game's thread submits bounded pure data
//!   jobs ([`jobs::JobFn`]), installs completions **in submission order**, and drops cancelled jobs without
//!   installing their bytes. [`jobs::CooperativeExecutor`] runs jobs on the browser loop (single);
//!   `jobs::ThreadExecutor` (native targets only) runs them on OS threads.
//! - `browser` (wasm32 + `+atomics` only): the Web Worker executor of the threaded artifact.
//! - [`variant`]: the pre-instantiation variant rule and the startup state machine (a failed worker bootstrap
//!   tears the threaded instance down and starts single exactly once; the game initializes once).
//! - [`recipe`]: the two artifacts' build steps (one target directory, distinct profiles), [`artifact`]: the
//!   optimized-artifact checks, [`resources`]: the generated worker module and loader probe.
//! - [`decode`] and [`fixture`]: reference decode jobs and the deterministic acceptance game.
//!
//! What this crate does not do (spec 141 § 4): Bevy's ECS stays cooperative in both artifacts (bevy_tasks
//! 0.20.0 picks its single-threaded pool on wasm whatever the features); DOM, WebAudio control and canvas
//! presentation stay on the main thread; no OffscreenCanvas. Shared memory is an optimization for data jobs,
//! not a play requirement.
//!
//! Agent status: [`ThreadsStatus`] (page `book/agents/web-games.md`, owned by the web agent phase).

pub mod artifact;
#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
pub mod browser;
pub mod decode;
pub mod fixture;
pub mod jobs;
pub mod recipe;
pub mod resources;
pub mod variant;

pub use jobs::{
    Cancel, Completion, CooperativeExecutor, Executor, JobError, JobFn, JobHandle, JobKind, JobQueue,
    JobStats, Limits, SubmitError, worker_pool_shut_down,
};
pub use variant::{Capabilities, FallbackReason, Phase, Startup, Variant, select_variant, worker_count};

/// The threads status a game reports to the agent protocol (`web.threads_status`, spec 141 § 10).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ThreadsStatus {
    /// The committed artifact.
    pub variant: Variant,
    /// Why single was chosen (`None` on threaded).
    pub fallback: Option<FallbackReason>,
    /// What the page reported.
    pub capabilities: Capabilities,
    /// Workers running (0 on single).
    pub workers: u32,
    /// Job counters.
    pub jobs: JobStats,
}

/// Every lowercase code this crate reports (fallback, submit and job codes).
pub const CODES: [&str; 11] = [
    "web_threads_not_isolated",
    "web_threads_shared_memory_blocked",
    "web_threads_workers_unavailable",
    "web_threads_worker_bootstrap_failed",
    "web_job_queue_full",
    "web_job_input_too_large",
    "web_job_queue_shut_down",
    "web_job_cancelled",
    "web_job_invalid",
    "web_job_too_large",
    "web_job_faulted",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_list_every_code_once() {
        let mut all: Vec<&str> = variant::FALLBACK_CODES.to_vec();
        all.extend(
            [
                SubmitError::QueueFull,
                SubmitError::InputTooLarge,
                SubmitError::ShutDown,
            ]
            .map(SubmitError::code),
        );
        all.extend(
            [
                JobError::Cancelled,
                JobError::Invalid,
                JobError::TooLarge,
                JobError::Faulted,
            ]
            .map(JobError::code),
        );
        assert_eq!(all, CODES.to_vec());
    }

    #[test]
    fn status_round_trips_as_json() {
        let s = ThreadsStatus {
            variant: Variant::Single,
            fallback: Some(FallbackReason::NotIsolated),
            capabilities: Capabilities::default(),
            workers: 0,
            jobs: JobStats::default(),
        };
        let text = serde_json::to_string(&s).unwrap_or_default();
        assert!(text.contains("\"variant\":\"single\""), "{text}");
        assert!(text.contains("\"fallback\":\"not_isolated\""), "{text}");
        assert_eq!(serde_json::from_str::<ThreadsStatus>(&text).ok(), Some(s));
    }
}
