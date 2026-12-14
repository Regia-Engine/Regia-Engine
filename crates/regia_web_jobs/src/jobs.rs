// SPDX-License-Identifier: MPL-2.0
//! The worker-job seam (spec 141 § 4): bounded pure data jobs, ordered installation, cancellation.
//!
//! A [`JobQueue`] lives on the game's thread (the browser main thread). It hands each job to an
//! [`Executor`]: [`CooperativeExecutor`] runs jobs on the caller's loop (the single artifact), `ThreadExecutor`
//! (native targets only) on OS threads, and the browser worker executor (threaded wasm artifact) on Web Workers.
//! Whatever the executor, [`JobQueue::install_ready`] hands completions to the game **in submission order**,
//! and a job cancelled before its installation is never installed, even when a worker already finished it.
//!
//! Main-thread rule: nothing here blocks the queue's thread. The queue reads a job's state with an atomic
//! load and takes its result with `Mutex::try_lock` (never `lock`), so the threaded artifact never reaches
//! `memory.atomic.wait` on the browser main thread; a contended result is simply taken on the next call.
//! Workers may block (they own the result lock while writing).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

/// A cancellation flag a job polls between bounded work units.
#[derive(Debug, Default)]
pub struct Cancel(AtomicBool);

impl Cancel {
    /// True once the job was cancelled; the job should return [`JobError::Cancelled`] soon.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Raise the flag (the queue does this through [`JobQueue::cancel`]; tests of job functions use it
    /// directly).
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Why a job produced no bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobError {
    /// The job saw its cancellation flag and stopped.
    Cancelled,
    /// The input was malformed.
    Invalid,
    /// The output would exceed the job's bound.
    TooLarge,
    /// The job faulted: it panicked on a native executor thread, or trapped its Web Worker's wasm instance
    /// (panic=abort). The worker that ran it is retired; later jobs still install in order.
    Faulted,
}

impl JobError {
    /// The stable lowercase code.
    pub fn code(self) -> &'static str {
        match self {
            JobError::Cancelled => "web_job_cancelled",
            JobError::Invalid => "web_job_invalid",
            JobError::TooLarge => "web_job_too_large",
            JobError::Faulted => "web_job_faulted",
        }
    }
}

/// A pure data job: input bytes in, output bytes out, polling [`Cancel`] between bounded units.
///
/// It must not touch the DOM, audio, the canvas, ECS state or any thread-local of the main thread: on the
/// threaded artifact it runs on a Web Worker.
pub type JobFn = fn(&[u8], &Cancel) -> Result<Vec<u8>, JobError>;

/// A named job function.
#[derive(Clone, Copy, Debug)]
pub struct JobKind {
    /// A short stable name (reports and agent status).
    pub name: &'static str,
    /// The function.
    pub run: JobFn,
}

const QUEUED: u32 = 0;
const RUNNING: u32 = 1;
const FINISHED: u32 = 2;

/// Id of the executor thread that ran a job: 0 is the queue's own thread, workers count from 1.
pub type ExecutorId = u32;

/// One submitted job, shared between the queue and the executor that runs it.
#[derive(Debug)]
pub struct JobSlot {
    seq: u64,
    kind: JobKind,
    state: AtomicU32,
    ran_on: AtomicU32,
    cancel: Cancel,
    input: Mutex<Option<Vec<u8>>>,
    output: Mutex<Option<Result<Vec<u8>, JobError>>>,
}

fn relock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A job function cannot poison these locks (it runs outside them); recover the data regardless.
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl JobSlot {
    /// Run the job on the calling executor thread. Called by executors only; a second call does nothing.
    pub fn run(&self, executor: ExecutorId) {
        if self
            .state
            .compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.ran_on.store(executor, Ordering::Relaxed);
        let input = relock(&self.input).take();
        let result = match input {
            _ if self.cancel.is_cancelled() => Err(JobError::Cancelled),
            // A panicking job must not leave its slot RUNNING (that would stall every later installation).
            // With panic=abort (the wasm artifacts) nothing unwinds: the worker executor reports the trap
            // and finishes the slot with `JobSlot::fault` instead.
            Some(bytes) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.kind.run)(&bytes, &self.cancel)
            }))
            .unwrap_or(Err(JobError::Faulted)),
            None => Err(JobError::Invalid),
        };
        *relock(&self.output) = Some(result);
        // Publish after the result is stored and its lock released.
        self.state.store(FINISHED, Ordering::Release);
    }

    /// Finish a job whose runner will never return (it trapped its Web Worker's wasm instance) with
    /// [`JobError::Faulted`]. Called by executors only, once they know the runner is gone. Only a running job
    /// changes (true); a queued or finished one is left alone (false). Never blocks: false when the result
    /// lock is held.
    pub fn fault(&self) -> bool {
        if self.state.load(Ordering::Acquire) != RUNNING {
            return false;
        }
        match self.output.try_lock() {
            Ok(mut g) => *g = Some(Err(JobError::Faulted)),
            Err(std::sync::TryLockError::Poisoned(p)) => *p.into_inner() = Some(Err(JobError::Faulted)),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        }
        self.state
            .compare_exchange(RUNNING, FINISHED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The submission sequence number.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// True once the job was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(crate) fn finished(&self) -> bool {
        self.state.load(Ordering::Acquire) == FINISHED
    }

    /// Take the result without blocking (`None` while the writer still holds the lock).
    fn try_take(&self) -> Option<Result<Vec<u8>, JobError>> {
        match self.output.try_lock() {
            Ok(mut g) => g.take(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().take(),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

/// Runs jobs somewhere.
pub trait Executor {
    /// Take a job; it must eventually run it (or drop it after its cancellation).
    fn dispatch(&mut self, slot: Arc<JobSlot>);
    /// Advance cooperative work on the caller's thread; a no-op for executors with their own threads.
    fn pump(&mut self) {}
}

/// The single artifact's executor: jobs run on the caller's loop, `jobs_per_pump` at a time.
#[derive(Debug)]
pub struct CooperativeExecutor {
    pending: VecDeque<Arc<JobSlot>>,
    jobs_per_pump: usize,
}

impl CooperativeExecutor {
    /// Run at most `jobs_per_pump` (at least one) jobs per [`Executor::pump`].
    pub fn new(jobs_per_pump: usize) -> Self {
        CooperativeExecutor {
            pending: VecDeque::new(),
            jobs_per_pump: jobs_per_pump.max(1),
        }
    }

    /// Jobs not yet run.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

impl Executor for CooperativeExecutor {
    fn dispatch(&mut self, slot: Arc<JobSlot>) {
        self.pending.push_back(slot);
    }

    fn pump(&mut self) {
        let mut ran = 0;
        while ran < self.jobs_per_pump {
            let Some(slot) = self.pending.pop_front() else {
                break;
            };
            if slot.is_cancelled() {
                // Never start a cancelled job; it is dropped at installation.
                continue;
            }
            slot.run(0);
            ran += 1;
        }
    }
}

/// A native executor on OS threads (tests the seam under real concurrency; not used by the wasm artifacts).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct ThreadExecutor {
    tx: Option<std::sync::mpsc::Sender<Arc<JobSlot>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ThreadExecutor {
    /// Start `workers` (at least one) threads, ids 1..=workers.
    pub fn new(workers: u32) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Arc<JobSlot>>();
        let rx = Arc::new(Mutex::new(rx));
        let mut threads = Vec::new();
        for id in 1..=workers.max(1) {
            let rx = Arc::clone(&rx);
            threads.push(
                std::thread::Builder::new()
                    .name(format!("regia-web-job-{id}"))
                    .spawn(move || {
                        loop {
                            let next = relock(&rx).recv();
                            match next {
                                Ok(slot) => slot.run(id),
                                Err(_) => break,
                            }
                        }
                    })?,
            );
        }
        Ok(ThreadExecutor {
            tx: Some(tx),
            threads,
        })
    }

    /// Stop accepting jobs and join every thread (jobs already dispatched finish first).
    pub fn shutdown(mut self) -> usize {
        self.stop()
    }

    fn stop(&mut self) -> usize {
        self.tx = None;
        let n = self.threads.len();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        n
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Executor for ThreadExecutor {
    fn dispatch(&mut self, slot: Arc<JobSlot>) {
        if let Some(tx) = &self.tx {
            if let Err(std::sync::mpsc::SendError(slot)) = tx.send(slot) {
                // Every thread exited: run here so the job still completes.
                slot.run(0);
            }
        } else {
            slot.run(0);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ThreadExecutor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Bounds on what a queue accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Jobs submitted and not yet installed or dropped.
    pub max_in_flight: usize,
    /// Bytes of input one job may carry.
    pub max_input_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_in_flight: 64,
            max_input_bytes: 8 << 20,
        }
    }
}

/// Why a submission was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitError {
    /// [`Limits::max_in_flight`] jobs are in flight.
    QueueFull,
    /// The input exceeds [`Limits::max_input_bytes`].
    InputTooLarge,
    /// The queue was shut down.
    ShutDown,
}

impl SubmitError {
    /// The stable lowercase code.
    pub fn code(self) -> &'static str {
        match self {
            SubmitError::QueueFull => "web_job_queue_full",
            SubmitError::InputTooLarge => "web_job_input_too_large",
            SubmitError::ShutDown => "web_job_queue_shut_down",
        }
    }
}

/// A submitted job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobHandle {
    /// Submission sequence number (installation order).
    pub seq: u64,
}

/// A job handed to the game.
#[derive(Debug, PartialEq, Eq)]
pub struct Completion {
    /// The job's handle.
    pub handle: JobHandle,
    /// The job kind's name.
    pub kind: &'static str,
    /// Which executor thread ran it (0 = the queue's thread).
    pub ran_on: ExecutorId,
    /// The output bytes or why there are none (never [`JobError::Cancelled`] for a job the game cancelled:
    /// those are dropped, not installed).
    pub result: Result<Vec<u8>, JobError>,
}

/// Counters for reports and the agent status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStats {
    /// Jobs accepted.
    pub submitted: u64,
    /// Jobs handed to the game.
    pub installed: u64,
    /// Cancelled jobs dropped without installation.
    pub cancelled_dropped: u64,
    /// Installations deferred because a worker still held the result lock (main thread never waits).
    pub contended_takes: u64,
    /// Jobs in flight now.
    pub in_flight: u64,
}

/// The game-side queue.
#[derive(Debug)]
pub struct JobQueue {
    next_seq: u64,
    in_flight: VecDeque<Arc<JobSlot>>,
    limits: Limits,
    stats: JobStats,
    shut_down: bool,
}

impl JobQueue {
    /// A queue with these bounds.
    pub fn new(limits: Limits) -> Self {
        JobQueue {
            next_seq: 0,
            in_flight: VecDeque::new(),
            limits,
            stats: JobStats::default(),
            shut_down: false,
        }
    }

    /// Submit a job; the executor gets it at once.
    pub fn submit(
        &mut self,
        exec: &mut dyn Executor,
        kind: JobKind,
        input: Vec<u8>,
    ) -> Result<JobHandle, SubmitError> {
        if self.shut_down {
            return Err(SubmitError::ShutDown);
        }
        if input.len() > self.limits.max_input_bytes {
            return Err(SubmitError::InputTooLarge);
        }
        if self.in_flight.len() >= self.limits.max_in_flight {
            return Err(SubmitError::QueueFull);
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let slot = Arc::new(JobSlot {
            seq,
            kind,
            state: AtomicU32::new(QUEUED),
            ran_on: AtomicU32::new(0),
            cancel: Cancel::default(),
            input: Mutex::new(Some(input)),
            output: Mutex::new(None),
        });
        self.in_flight.push_back(Arc::clone(&slot));
        self.stats.submitted += 1;
        exec.dispatch(slot);
        Ok(JobHandle { seq })
    }

    /// Cancel a job that is not installed yet. Returns false when it was already installed or dropped.
    /// A cancelled job's bytes are never installed, even if a worker finishes it afterwards.
    pub fn cancel(&mut self, handle: JobHandle) -> bool {
        match self.in_flight.iter().find(|s| s.seq == handle.seq) {
            Some(slot) if !slot.is_cancelled() => {
                slot.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// Install every job that is ready **in submission order**: stops at the first job still running.
    /// Cancelled jobs are dropped as soon as they reach the head, finished or not. Returns how many were
    /// installed.
    pub fn install_ready(&mut self, mut install: impl FnMut(Completion)) -> usize {
        let mut n = 0;
        while let Some(head) = self.in_flight.front() {
            if head.is_cancelled() {
                self.in_flight.pop_front();
                self.stats.cancelled_dropped += 1;
                continue;
            }
            if !head.finished() {
                break;
            }
            let Some(result) = head.try_take() else {
                self.stats.contended_takes += 1;
                break;
            };
            let completion = Completion {
                handle: JobHandle { seq: head.seq },
                kind: head.kind.name,
                ran_on: head.ran_on.load(Ordering::Relaxed),
                result,
            };
            self.in_flight.pop_front();
            self.stats.installed += 1;
            n += 1;
            install(completion);
        }
        n
    }

    /// Cancel everything in flight and refuse new jobs; [`JobQueue::install_ready`] then drops them.
    pub fn shutdown(&mut self) {
        self.shut_down = true;
        for slot in &self.in_flight {
            slot.cancel.cancel();
        }
    }

    /// Jobs submitted and not yet installed or dropped.
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Counters.
    pub fn stats(&self) -> JobStats {
        JobStats {
            in_flight: self.in_flight.len() as u64,
            ..self.stats
        }
    }
}

/// The worker pool's orderly-shutdown predicate: true only after shutdown began and every spawned worker gave
/// its last answer (`closed` after destroying its thread state, or `fault` when a job trapped it), or when the
/// pool failed (a worker that failed to load never answers). Never true before shutdown began, and never
/// vacuously true while workers are still bootstrapping.
pub fn worker_pool_shut_down(
    shutting_down: bool,
    spawned: u32,
    closed: u32,
    faulted: u32,
    failed: bool,
) -> bool {
    shutting_down && (failed || closed.saturating_add(faulted) >= spawned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo(input: &[u8], _: &Cancel) -> Result<Vec<u8>, JobError> {
        Ok(input.to_vec())
    }

    fn reject(_: &[u8], _: &Cancel) -> Result<Vec<u8>, JobError> {
        Err(JobError::Invalid)
    }

    const ECHO: JobKind = JobKind {
        name: "echo",
        run: echo,
    };
    const REJECT: JobKind = JobKind {
        name: "reject",
        run: reject,
    };

    /// An executor that runs jobs only when told, in any order: models out-of-order worker completion.
    #[derive(Default)]
    struct Manual(Vec<Arc<JobSlot>>);

    impl Executor for Manual {
        fn dispatch(&mut self, slot: Arc<JobSlot>) {
            self.0.push(slot);
        }
    }

    impl Manual {
        fn run_seq(&self, seq: u64, id: ExecutorId) {
            if let Some(s) = self.0.iter().find(|s| s.seq == seq) {
                s.run(id);
            }
        }
    }

    fn drain(q: &mut JobQueue) -> Vec<(u64, Result<Vec<u8>, JobError>)> {
        let mut out = Vec::new();
        q.install_ready(|c| out.push((c.handle.seq, c.result)));
        out
    }

    #[test]
    fn out_of_order_completions_install_in_submission_order() {
        let mut ex = Manual::default();
        let mut q = JobQueue::new(Limits::default());
        for i in 0..4u8 {
            q.submit(&mut ex, ECHO, vec![i]).ok();
        }
        ex.run_seq(3, 2);
        ex.run_seq(1, 1);
        assert!(drain(&mut q).is_empty(), "head (0) unfinished: nothing installs");
        ex.run_seq(0, 1);
        assert_eq!(drain(&mut q), vec![(0, Ok(vec![0])), (1, Ok(vec![1]))]);
        ex.run_seq(2, 3);
        assert_eq!(drain(&mut q), vec![(2, Ok(vec![2])), (3, Ok(vec![3]))]);
        assert_eq!(q.stats().installed, 4);
        assert_eq!(q.in_flight(), 0);
    }

    #[test]
    fn a_job_cancelled_after_a_worker_finished_it_never_installs_its_bytes() {
        let mut ex = Manual::default();
        let mut q = JobQueue::new(Limits::default());
        let a = q.submit(&mut ex, ECHO, vec![1]).ok();
        let b = q.submit(&mut ex, ECHO, vec![2]).ok();
        ex.run_seq(0, 1);
        ex.run_seq(1, 1);
        // Finished on the worker but not installed yet: cancellation still wins.
        assert!(a.is_some_and(|h| q.cancel(h)));
        assert_eq!(drain(&mut q), vec![(1, Ok(vec![2]))]);
        assert_eq!(q.stats().cancelled_dropped, 1);
        // Already installed: cancel reports no effect.
        assert!(b.is_some_and(|h| !q.cancel(h)));
    }

    #[test]
    fn a_cancelled_unfinished_head_does_not_block_later_jobs() {
        let mut ex = Manual::default();
        let mut q = JobQueue::new(Limits::default());
        let a = q.submit(&mut ex, ECHO, vec![1]).ok();
        q.submit(&mut ex, ECHO, vec![2]).ok();
        ex.run_seq(1, 1);
        assert!(a.is_some_and(|h| q.cancel(h)));
        assert_eq!(drain(&mut q), vec![(1, Ok(vec![2]))]);
        // The worker finishes the cancelled job late; nothing more installs.
        ex.run_seq(0, 1);
        assert!(drain(&mut q).is_empty());
    }

    #[test]
    fn failed_jobs_install_in_order_with_their_error() {
        let mut ex = CooperativeExecutor::new(8);
        let mut q = JobQueue::new(Limits::default());
        q.submit(&mut ex, REJECT, vec![]).ok();
        q.submit(&mut ex, ECHO, vec![9]).ok();
        ex.pump();
        assert_eq!(drain(&mut q), vec![(0, Err(JobError::Invalid)), (1, Ok(vec![9]))]);
    }

    #[test]
    fn bounds_refuse_without_side_effects() {
        let mut ex = CooperativeExecutor::new(1);
        let mut q = JobQueue::new(Limits {
            max_in_flight: 2,
            max_input_bytes: 4,
        });
        assert_eq!(
            q.submit(&mut ex, ECHO, vec![0; 5]),
            Err(SubmitError::InputTooLarge)
        );
        assert!(q.submit(&mut ex, ECHO, vec![0]).is_ok());
        assert!(q.submit(&mut ex, ECHO, vec![0]).is_ok());
        assert_eq!(q.submit(&mut ex, ECHO, vec![0]), Err(SubmitError::QueueFull));
        assert_eq!(q.stats().submitted, 2);
        assert_eq!(ex.pending(), 2);
    }

    #[test]
    fn cooperative_pump_is_bounded_and_skips_cancelled_jobs() {
        let mut ex = CooperativeExecutor::new(2);
        let mut q = JobQueue::new(Limits::default());
        let handles: Vec<_> = (0..5u8)
            .filter_map(|i| q.submit(&mut ex, ECHO, vec![i]).ok())
            .collect();
        assert!(q.cancel(handles[1]));
        ex.pump();
        // Ran 0 and 2 (1 skipped without counting toward the budget).
        assert_eq!(ex.pending(), 2);
        assert_eq!(drain(&mut q), vec![(0, Ok(vec![0])), (2, Ok(vec![2]))]);
        ex.pump();
        assert_eq!(drain(&mut q), vec![(3, Ok(vec![3])), (4, Ok(vec![4]))]);
    }

    #[test]
    fn a_held_result_lock_defers_installation_instead_of_waiting() {
        let mut ex = Manual::default();
        let mut q = JobQueue::new(Limits::default());
        q.submit(&mut ex, ECHO, vec![7]).ok();
        ex.run_seq(0, 1);
        let held = relock(&ex.0[0].output);
        assert!(drain(&mut q).is_empty());
        assert_eq!(q.stats().contended_takes, 1);
        drop(held);
        assert_eq!(drain(&mut q), vec![(0, Ok(vec![7]))]);
    }

    #[test]
    fn shutdown_cancels_in_flight_and_refuses_new_jobs() {
        let mut ex = Manual::default();
        let mut q = JobQueue::new(Limits::default());
        q.submit(&mut ex, ECHO, vec![1]).ok();
        q.shutdown();
        assert_eq!(q.submit(&mut ex, ECHO, vec![1]), Err(SubmitError::ShutDown));
        ex.run_seq(0, 1);
        assert!(drain(&mut q).is_empty());
        assert_eq!(q.in_flight(), 0);
    }

    #[test]
    fn a_job_whose_runner_trapped_is_faulted_and_installs_in_turn() {
        let mut ex = Manual::default();
        let mut q = JobQueue::new(Limits::default());
        q.submit(&mut ex, ECHO, vec![1]).ok();
        q.submit(&mut ex, ECHO, vec![2]).ok();
        // Model a worker trap: the slot was claimed (RUNNING) and its runner never returns.
        ex.0[0].state.store(RUNNING, Ordering::Release);
        ex.run_seq(1, 2);
        assert!(drain(&mut q).is_empty(), "a running head holds later jobs");
        assert!(ex.0[0].fault());
        assert!(!ex.0[0].fault(), "only a running job is faulted, once");
        assert!(!ex.0[1].fault(), "a finished job keeps its result");
        assert_eq!(drain(&mut q), vec![(0, Err(JobError::Faulted)), (1, Ok(vec![2]))]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_panicking_job_is_faulted_on_the_cooperative_executor() {
        fn boom(_: &[u8], _: &Cancel) -> Result<Vec<u8>, JobError> {
            panic!("unit-test fault")
        }
        let mut ex = CooperativeExecutor::new(8);
        let mut q = JobQueue::new(Limits::default());
        q.submit(
            &mut ex,
            JobKind {
                name: "boom",
                run: boom,
            },
            vec![],
        )
        .ok();
        q.submit(&mut ex, ECHO, vec![3]).ok();
        ex.pump();
        assert_eq!(drain(&mut q), vec![(0, Err(JobError::Faulted)), (1, Ok(vec![3]))]);
    }

    /// Never vacuously closed (0 >= 0) before or right after shutdown begins.
    #[test]
    fn the_pool_is_shut_down_only_after_every_spawned_worker_answered() {
        assert!(!worker_pool_shut_down(false, 0, 0, 0, false));
        assert!(
            !worker_pool_shut_down(false, 3, 3, 0, false),
            "shutdown not begun"
        );
        assert!(
            !worker_pool_shut_down(true, 3, 0, 0, false),
            "workers still bootstrapping"
        );
        assert!(!worker_pool_shut_down(true, 3, 2, 0, false));
        assert!(
            worker_pool_shut_down(true, 3, 2, 1, false),
            "a faulted worker's last answer counts"
        );
        assert!(worker_pool_shut_down(true, 3, 3, 0, false));
        assert!(
            worker_pool_shut_down(true, 3, 0, 0, true),
            "a failed pool never answers"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn os_threads_install_in_submission_order() {
        let Ok(mut ex) = ThreadExecutor::new(3) else {
            panic!("spawn threads")
        };
        let mut q = JobQueue::new(Limits::default());
        for i in 0..32u8 {
            q.submit(&mut ex, ECHO, vec![i]).ok();
        }
        let mut got = Vec::new();
        // Fixed step count; joining the threads below guarantees everything finished.
        assert_eq!(ex.shutdown(), 3);
        q.install_ready(|c| {
            assert_ne!(c.ran_on, 0, "ran on a worker thread");
            got.push(c.handle.seq);
        });
        assert_eq!(got, (0..32).collect::<Vec<_>>());
    }
}
