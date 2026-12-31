// SPDX-License-Identifier: MPL-2.0
//! Startup handshake and lifecycle loop for the display vsync worker thread.
//!
//! Used by Android's `AChoreographer` thread (`platform/android/vsync.rs`) and exercised directly
//! under `#[cfg(test)]` on every host with deterministic fake loopers.
//!
//! Startup uses a two-phase mutex/condvar handshake (`Pending -> Ready -> Accepted | Cancelled`).
//! If the caller times out and falls back to software pacing, it sets `flags.stop`, transitions
//! the handshake to `Cancelled`, wakes any late-ready worker waiting for confirmation, and wakes
//! its looper handle if one was already published. A worker that reaches readiness either before
//! or after cancellation sees `Cancelled` and exits without entering the poll loop, leaving
//! software pacing as the sole active source.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use regia_core::clock::Instant;

/// Shared lifecycle flags between [`VsyncWorker`] and the worker thread.
#[derive(Default)]
pub(crate) struct VsyncFlags {
    /// Whether the app is in the foreground and should post frame callbacks.
    pub(crate) active: AtomicBool,
    /// Signals the worker loop to exit.
    pub(crate) stop: AtomicBool,
}

/// Cross-thread handle that wakes the worker's looper out of `poll_once`.
pub(crate) trait WakeHandle: Send + 'static {
    /// Wakes the worker looper (sticky if called before the next `poll_once`).
    fn wake(&self);
}

/// Stack-bound looper operations invoked inside the worker's poll loop.
pub(crate) trait LooperStep {
    /// Requests the next vsync callback when active and not already posted.
    fn post_if_active(&mut self);

    /// Polls the looper once, blocking until a callback or wake.
    fn poll_once(&mut self) -> Result<(), String>;
}

/// Prepared worker state created on the worker thread before entering the poll loop.
pub(crate) trait PreparedWorker {
    /// Enters the poll loop, passing a stack-bound [`LooperStep`] to `drive`.
    fn run_with<R>(self, flags: &Arc<VsyncFlags>, drive: impl FnOnce(&mut dyn LooperStep) -> R) -> R;
}

/// Platform backend spawned onto the vsync worker thread.
pub(crate) trait VsyncWorkerBackend: Send + 'static {
    /// Cross-thread wake handle returned to the caller when startup succeeds.
    type Wake: WakeHandle;
    /// Per-thread prepared looper state.
    type Prepared: PreparedWorker;

    /// Runs on the worker thread to prepare the looper and platform tick source.
    fn prepare(self) -> Option<(Self::Wake, i32, Self::Prepared)>;
}

/// A running vsync worker owned by the frame loop.
pub(crate) struct VsyncWorker<W: WakeHandle> {
    looper: W,
    flags: Arc<VsyncFlags>,
    thread_id: i32,
}

impl<W: WakeHandle> VsyncWorker<W> {
    /// The kernel id of the worker thread, for the frame loop's performance hint session.
    pub(crate) fn thread_id(&self) -> Option<i32> {
        Some(self.thread_id)
    }

    /// Starts or stops posting ticks. An inactive worker sleeps in its looper.
    pub(crate) fn set_active(&self, active: bool) {
        self.flags.active.store(active, Ordering::Release);
        self.looper.wake();
    }
}

impl<W: WakeHandle> Drop for VsyncWorker<W> {
    fn drop(&mut self) {
        self.flags.stop.store(true, Ordering::Release);
        self.looper.wake();
    }
}

enum HandshakeState<W> {
    /// Worker is still preparing its looper and platform source.
    Pending,
    /// Worker published its wake handle, thread ID, and readiness time, or reported failure.
    Ready(Option<(W, i32, Instant)>),
    /// Caller accepted the worker and owns its [`VsyncWorker`] handle.
    Accepted,
    /// Caller fell back or unwound; worker must exit without polling.
    Cancelled,
}

struct StartHandshake<W> {
    state: Mutex<HandshakeState<W>>,
    cv: Condvar,
}

impl<W> StartHandshake<W> {
    fn new() -> Self {
        Self {
            state: Mutex::new(HandshakeState::Pending),
            cv: Condvar::new(),
        }
    }
}

/// Ensures the caller is woken immediately if the worker unwinds during `prepare`.
struct WorkerInitGuard<'a, W> {
    handshake: &'a StartHandshake<W>,
    published: bool,
}

impl<W> Drop for WorkerInitGuard<'_, W> {
    fn drop(&mut self) {
        if !self.published {
            let mut guard = self
                .handshake
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if matches!(*guard, HandshakeState::Pending) {
                *guard = HandshakeState::Ready(None);
                self.handshake.cv.notify_all();
            }
        }
    }
}

/// Ensures the worker cannot block forever waiting for confirmation if the caller unwinds.
struct CallerCancelGuard<'a, W: WakeHandle> {
    handshake: &'a StartHandshake<W>,
    flags: &'a VsyncFlags,
    active: bool,
}

impl<W: WakeHandle> Drop for CallerCancelGuard<'_, W> {
    fn drop(&mut self) {
        if self.active {
            self.flags.stop.store(true, Ordering::Release);
            let late_wake = {
                let mut guard = self
                    .handshake
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let prev = std::mem::replace(&mut *guard, HandshakeState::Cancelled);
                self.handshake.cv.notify_all();
                match prev {
                    HandshakeState::Ready(Some((wake, _, _))) => Some(wake),
                    _ => None,
                }
            };
            if let Some(wake) = late_wake {
                wake.wake();
            }
        }
    }
}

#[cfg(test)]
struct ReadySignal {
    published: Mutex<bool>,
    cv: Condvar,
}

#[cfg(test)]
impl ReadySignal {
    fn new() -> Self {
        Self {
            published: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn mark_published(&self) {
        let mut guard = self.published.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = true;
        self.cv.notify_all();
    }

    fn wait_until_published(&self) {
        let mut guard = self.published.lock().unwrap_or_else(PoisonError::into_inner);
        while !*guard {
            guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// How [`start_worker_with_policy`] waits for worker readiness.
enum WaitPolicy {
    /// Production wait bounded by `timeout`.
    Timeout(Duration),
    /// Run the production wait after the worker has published readiness.
    #[cfg(test)]
    TimeoutAfterReady(Duration),
    /// Deterministic test wait: block until ready without a wall-clock timeout.
    #[cfg(test)]
    WaitForReady,
    /// Deterministic test timeout: run the hook while the startup handshake is still open,
    /// then take the fallback cancellation branch.
    #[cfg(test)]
    TimeoutThen(Box<dyn FnOnce(&ReadySignal)>),
}

fn worker_loop<B: VsyncWorkerBackend>(
    backend: B,
    flags: Arc<VsyncFlags>,
    handshake: Arc<StartHandshake<B::Wake>>,
    #[cfg(test)] ready_signal: Arc<ReadySignal>,
) {
    let mut init_guard = WorkerInitGuard {
        handshake: &handshake,
        published: false,
    };
    let Some((wake, thread_id, prepared)) = backend.prepare() else {
        let mut guard = handshake.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*guard, HandshakeState::Pending) {
            *guard = HandshakeState::Ready(None);
            handshake.cv.notify_all();
        }
        init_guard.published = true;
        drop(guard);
        #[cfg(test)]
        ready_signal.mark_published();
        return;
    };

    let accepted = {
        let mut guard = handshake.state.lock().unwrap_or_else(PoisonError::into_inner);
        init_guard.published = true;
        match *guard {
            HandshakeState::Pending => {
                *guard = HandshakeState::Ready(Some((wake, thread_id, Instant::now())));
                handshake.cv.notify_all();
                #[cfg(test)]
                ready_signal.mark_published();
                while matches!(*guard, HandshakeState::Ready(_)) {
                    guard = handshake.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
                }
                matches!(*guard, HandshakeState::Accepted)
            }
            HandshakeState::Cancelled | HandshakeState::Ready(_) | HandshakeState::Accepted => {
                #[cfg(test)]
                ready_signal.mark_published();
                false
            }
        }
    };

    if !accepted || flags.stop.load(Ordering::Acquire) {
        return;
    }

    prepared.run_with(&flags, |looper| {
        while !flags.stop.load(Ordering::Acquire) {
            looper.post_if_active();
            if let Err(err) = looper.poll_once() {
                tracing::warn!(target: "regia_platform", "vsync thread: looper error ({err})");
                return;
            }
        }
    });
}

fn wait_with_timeout<W>(
    handshake: &StartHandshake<W>,
    timeout: Duration,
    started_at: Instant,
) -> (MutexGuard<'_, HandshakeState<W>>, bool) {
    let deadline = started_at.checked_add(timeout);
    let mut guard = handshake.state.lock().unwrap_or_else(PoisonError::into_inner);
    let mut expired = false;
    while matches!(*guard, HandshakeState::Pending) {
        let remaining = deadline.map_or(timeout, |end| end.saturating_duration_since(Instant::now()));
        if remaining.is_zero() {
            expired = true;
            break;
        }
        let (next_guard, wait_res) = handshake
            .cv
            .wait_timeout(guard, remaining)
            .unwrap_or_else(PoisonError::into_inner);
        guard = next_guard;
        if wait_res.timed_out() && matches!(*guard, HandshakeState::Pending) {
            expired = true;
            break;
        }
    }
    // The worker can publish before the waiter reacquires the mutex after its deadline.
    expired |= matches!(*guard, HandshakeState::Ready(Some((_, _, ready_at)))
        if deadline.is_some_and(|end| ready_at >= end));
    (guard, expired)
}

fn start_worker_with_policy<B: VsyncWorkerBackend>(
    name: &str,
    backend: B,
    policy: WaitPolicy,
) -> (Option<VsyncWorker<B::Wake>>, Option<std::thread::JoinHandle<()>>) {
    let flags = Arc::new(VsyncFlags::default());
    let handshake = Arc::new(StartHandshake::<B::Wake>::new());
    let thread_flags = Arc::clone(&flags);
    let thread_handshake = Arc::clone(&handshake);
    #[cfg(test)]
    let ready_signal = Arc::new(ReadySignal::new());
    #[cfg(test)]
    let thread_signal = Arc::clone(&ready_signal);

    let started_at = Instant::now();
    let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
        worker_loop(
            backend,
            thread_flags,
            thread_handshake,
            #[cfg(test)]
            thread_signal,
        );
    });
    let handle = match spawned {
        Ok(handle) => handle,
        Err(err) => {
            tracing::warn!(target: "regia_platform", "frame pacing: cannot start the vsync thread: {err}");
            return (None, None);
        }
    };

    let mut cancel_guard = CallerCancelGuard {
        handshake: &handshake,
        flags: &flags,
        active: true,
    };

    let (mut guard, timed_out) = match policy {
        WaitPolicy::Timeout(timeout) => wait_with_timeout(&handshake, timeout, started_at),
        #[cfg(test)]
        WaitPolicy::TimeoutAfterReady(timeout) => {
            ready_signal.wait_until_published();
            wait_with_timeout(&handshake, timeout, started_at)
        }
        #[cfg(test)]
        WaitPolicy::WaitForReady => {
            let mut guard = handshake.state.lock().unwrap_or_else(PoisonError::into_inner);
            while matches!(*guard, HandshakeState::Pending) {
                guard = handshake.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
            }
            (guard, false)
        }
        #[cfg(test)]
        WaitPolicy::TimeoutThen(hook) => {
            hook(&ready_signal);
            let guard = handshake.state.lock().unwrap_or_else(PoisonError::into_inner);
            (guard, true)
        }
    };

    let (worker, late_wake) = if timed_out {
        flags.stop.store(true, Ordering::Release);
        let prev = std::mem::replace(&mut *guard, HandshakeState::Cancelled);
        handshake.cv.notify_all();
        let wake = match prev {
            HandshakeState::Ready(Some((wake, _, _))) => Some(wake),
            _ => None,
        };
        tracing::warn!(target: "regia_platform", "frame pacing: the vsync thread did not start");
        (None, wake)
    } else {
        let prev = std::mem::replace(&mut *guard, HandshakeState::Cancelled);
        match prev {
            HandshakeState::Ready(Some((looper, thread_id, _))) => {
                *guard = HandshakeState::Accepted;
                handshake.cv.notify_all();
                (
                    Some(VsyncWorker {
                        looper,
                        flags: Arc::clone(&flags),
                        thread_id,
                    }),
                    None,
                )
            }
            HandshakeState::Ready(None) => {
                handshake.cv.notify_all();
                tracing::warn!(target: "regia_platform", "frame pacing: no choreographer on the vsync thread");
                (None, None)
            }
            HandshakeState::Pending | HandshakeState::Accepted | HandshakeState::Cancelled => {
                flags.stop.store(true, Ordering::Release);
                handshake.cv.notify_all();
                tracing::warn!(target: "regia_platform", "frame pacing: the vsync thread did not start");
                (None, None)
            }
        }
    };
    drop(guard);

    cancel_guard.active = false;
    if let Some(wake) = late_wake {
        wake.wake();
    }

    (worker, Some(handle))
}

/// Spawns the named vsync worker and waits up to `timeout` for it to become ready.
#[cfg(target_os = "android")]
pub(crate) fn start_worker<B: VsyncWorkerBackend>(
    name: &str,
    backend: B,
    timeout: Duration,
) -> Option<VsyncWorker<B::Wake>> {
    let (worker, _handle) = start_worker_with_policy(name, backend, WaitPolicy::Timeout(timeout));
    worker
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
    use std::sync::{Condvar, Mutex, PoisonError};

    use super::*;
    use crate::frame_pacing::{DisplayPacer, PacingMode, PacingSource, VsyncTicks};

    struct Gate {
        open: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                open: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        fn open(&self) {
            let mut guard = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = true;
            self.cv.notify_all();
        }

        fn wait(&self) {
            let mut guard = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            while !*guard {
                guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    struct FakeWakeState {
        pending_wakes: usize,
        total_wakes: usize,
    }

    struct FakeWake {
        state: Arc<(Mutex<FakeWakeState>, Condvar)>,
    }

    impl Clone for FakeWake {
        fn clone(&self) -> Self {
            Self {
                state: Arc::clone(&self.state),
            }
        }
    }

    impl FakeWake {
        fn new() -> Self {
            Self {
                state: Arc::new((
                    Mutex::new(FakeWakeState {
                        pending_wakes: 0,
                        total_wakes: 0,
                    }),
                    Condvar::new(),
                )),
            }
        }

        fn wait_for_wake(&self) {
            let (lock, cv) = &*self.state;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while state.pending_wakes == 0 {
                state = cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            state.pending_wakes -= 1;
        }

        fn total_wakes(&self) -> usize {
            let (lock, _) = &*self.state;
            lock.lock().unwrap_or_else(PoisonError::into_inner).total_wakes
        }
    }

    impl WakeHandle for FakeWake {
        fn wake(&self) {
            let (lock, cv) = &*self.state;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.pending_wakes += 1;
            state.total_wakes += 1;
            cv.notify_all();
        }
    }

    struct FakeMetrics {
        prepare_entered: Gate,
        allow_prepare: Gate,
        post_calls: AtomicUsize,
        poll_calls: AtomicUsize,
        leaked_polling: AtomicBool,
        next_tick_ns: AtomicU64,
    }

    impl FakeMetrics {
        fn new() -> Self {
            Self {
                prepare_entered: Gate::new(),
                allow_prepare: Gate::new(),
                post_calls: AtomicUsize::new(0),
                poll_calls: AtomicUsize::new(0),
                leaked_polling: AtomicBool::new(false),
                next_tick_ns: AtomicU64::new(16_666_667),
            }
        }
    }

    enum FakePollMode {
        /// Bounded non-blocking polls: detects a leaked polling loop deterministically without hanging.
        Bounded(usize),
        /// Real blocking poll that waits for `FakeWake::wake()`.
        Blocking,
    }

    struct FakeBackend {
        metrics: Arc<FakeMetrics>,
        wake: FakeWake,
        ticks: Arc<VsyncTicks>,
        thread_id: i32,
        available: bool,
        panic_in_prepare: bool,
        poll_mode: FakePollMode,
    }

    struct FakePrepared {
        metrics: Arc<FakeMetrics>,
        wake: FakeWake,
        ticks: Arc<VsyncTicks>,
        poll_mode: FakePollMode,
    }

    struct FakeLooper<'a> {
        metrics: &'a FakeMetrics,
        wake: &'a FakeWake,
        ticks: &'a VsyncTicks,
        flags: &'a VsyncFlags,
        poll_mode: &'a FakePollMode,
        posted: bool,
    }

    impl LooperStep for FakeLooper<'_> {
        fn post_if_active(&mut self) {
            if self.posted
                || self.flags.stop.load(Ordering::Acquire)
                || !self.flags.active.load(Ordering::Acquire)
            {
                return;
            }
            self.posted = true;
            self.metrics.post_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn poll_once(&mut self) -> Result<(), String> {
            let count = self.metrics.poll_calls.fetch_add(1, Ordering::SeqCst) + 1;
            match self.poll_mode {
                FakePollMode::Bounded(limit) => {
                    if self.posted && !self.flags.stop.load(Ordering::Acquire) {
                        let ts = self.metrics.next_tick_ns.fetch_add(16_666_667, Ordering::SeqCst);
                        self.ticks.tick_delivered(ts, ts + 200_000);
                        self.posted = false;
                    }
                    if count > *limit {
                        self.metrics.leaked_polling.store(true, Ordering::SeqCst);
                        return Err("worker continued polling past test bound".to_owned());
                    }
                    Ok(())
                }
                FakePollMode::Blocking => {
                    self.wake.wait_for_wake();
                    if self.posted && !self.flags.stop.load(Ordering::Acquire) {
                        let ts = self.metrics.next_tick_ns.fetch_add(16_666_667, Ordering::SeqCst);
                        self.ticks.tick_delivered(ts, ts + 200_000);
                        self.posted = false;
                    }
                    Ok(())
                }
            }
        }
    }

    impl PreparedWorker for FakePrepared {
        fn run_with<R>(self, flags: &Arc<VsyncFlags>, drive: impl FnOnce(&mut dyn LooperStep) -> R) -> R {
            let mut looper = FakeLooper {
                metrics: &self.metrics,
                wake: &self.wake,
                ticks: &self.ticks,
                flags,
                poll_mode: &self.poll_mode,
                posted: false,
            };
            drive(&mut looper)
        }
    }

    impl VsyncWorkerBackend for FakeBackend {
        type Wake = FakeWake;
        type Prepared = FakePrepared;

        fn prepare(self) -> Option<(Self::Wake, i32, Self::Prepared)> {
            self.metrics.prepare_entered.open();
            self.metrics.allow_prepare.wait();
            assert!(!self.panic_in_prepare, "simulated worker prepare panic");
            if !self.available {
                return None;
            }
            Some((
                self.wake.clone(),
                self.thread_id,
                FakePrepared {
                    metrics: self.metrics,
                    wake: self.wake,
                    ticks: self.ticks,
                    poll_mode: self.poll_mode,
                },
            ))
        }
    }

    /// If the worker signals ready after timeout fired but before the handshake
    /// closes, fallback must cancel the late-ready worker so it does not keep polling and
    /// leaves software pacing as the sole source.
    #[test]
    fn kib_platform_async_lifetime_vsync_late_ready_after_timeout_cancels_worker() {
        let metrics = Arc::new(FakeMetrics::new());
        let wake = FakeWake::new();
        let ticks = VsyncTicks::new();
        let backend = FakeBackend {
            metrics: Arc::clone(&metrics),
            wake: wake.clone(),
            ticks: Arc::clone(&ticks),
            thread_id: 42,
            available: true,
            panic_in_prepare: false,
            poll_mode: FakePollMode::Bounded(4),
        };
        let hook_metrics = Arc::clone(&metrics);
        let (worker, handle) = start_worker_with_policy(
            "test-vsync-late-ready",
            backend,
            WaitPolicy::TimeoutThen(Box::new(move |ready_signal| {
                hook_metrics.prepare_entered.wait();
                hook_metrics.allow_prepare.open();
                ready_signal.wait_until_published();
            })),
        );
        assert!(worker.is_none(), "timeout must fall back to software pacing");
        handle
            .expect("worker thread spawned")
            .join()
            .expect("worker thread exited cleanly");
        assert!(
            !metrics.leaked_polling.load(Ordering::SeqCst),
            "late-ready pacing worker continued polling after fallback"
        );
        assert_eq!(
            metrics.poll_calls.load(Ordering::SeqCst),
            0,
            "cancelled late-ready worker must not enter poll loop"
        );
        assert_eq!(metrics.post_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ticks.total(), 0);
        assert!(
            wake.total_wakes() >= 1,
            "cancelling a late-ready worker also wakes its published looper handle"
        );
        let pacer = DisplayPacer::new(Arc::clone(&ticks), PacingSource::Choreographer, || 0);
        let report = pacer.report(PacingMode::Auto);
        assert_eq!(
            report.source,
            PacingSource::Software,
            "fallback leaves software pacing as the sole active source"
        );
        assert_eq!(report.ticks, 0);
    }

    /// If the worker finishes preparation after fallback has already cancelled, it exits
    /// immediately without posting callbacks or polling.
    #[test]
    fn kib_platform_async_lifetime_vsync_ready_after_cancel_exits_without_polling() {
        let metrics = Arc::new(FakeMetrics::new());
        let wake = FakeWake::new();
        let ticks = VsyncTicks::new();
        let backend = FakeBackend {
            metrics: Arc::clone(&metrics),
            wake,
            ticks: Arc::clone(&ticks),
            thread_id: 77,
            available: true,
            panic_in_prepare: false,
            poll_mode: FakePollMode::Bounded(4),
        };
        let hook_metrics = Arc::clone(&metrics);
        let (worker, handle) = start_worker_with_policy(
            "test-vsync-after-cancel",
            backend,
            WaitPolicy::TimeoutThen(Box::new(move |_ready_signal| {
                hook_metrics.prepare_entered.wait();
            })),
        );
        assert!(worker.is_none(), "timeout must fall back to software pacing");
        metrics.allow_prepare.open();
        handle
            .expect("worker thread spawned")
            .join()
            .expect("worker thread exited cleanly");
        assert!(!metrics.leaked_polling.load(Ordering::SeqCst));
        assert_eq!(metrics.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(metrics.post_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ticks.total(), 0);
    }

    /// A worker that publishes after the startup deadline cannot become the tick source.
    #[test]
    fn kib_platform_async_lifetime_vsync_expired_ready_is_rejected() {
        let metrics = Arc::new(FakeMetrics::new());
        let ticks = VsyncTicks::new();
        metrics.allow_prepare.open();
        let backend = FakeBackend {
            metrics: Arc::clone(&metrics),
            wake: FakeWake::new(),
            ticks: Arc::clone(&ticks),
            thread_id: 89,
            available: true,
            panic_in_prepare: false,
            poll_mode: FakePollMode::Bounded(4),
        };
        let (worker, handle) = start_worker_with_policy(
            "test-vsync-expired-ready",
            backend,
            WaitPolicy::TimeoutAfterReady(Duration::ZERO),
        );
        let fell_back = worker.is_none();
        drop(worker);
        handle
            .expect("worker thread spawned")
            .join()
            .expect("worker thread exited cleanly");
        assert!(fell_back, "readiness after the deadline must not be accepted");
        assert_eq!(metrics.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ticks.total(), 0);
    }

    /// Production `WaitPolicy::Timeout(Duration::ZERO)` cancels a pending worker before
    /// it finishes preparation so releasing it later yields zero polls and zero ticks.
    #[test]
    fn kib_platform_async_lifetime_vsync_zero_timeout_cancels_pending_worker() {
        let metrics = Arc::new(FakeMetrics::new());
        let wake = FakeWake::new();
        let ticks = VsyncTicks::new();
        let backend = FakeBackend {
            metrics: Arc::clone(&metrics),
            wake,
            ticks: Arc::clone(&ticks),
            thread_id: 88,
            available: true,
            panic_in_prepare: false,
            poll_mode: FakePollMode::Bounded(4),
        };
        let (worker, handle) = start_worker_with_policy(
            "test-vsync-zero-timeout",
            backend,
            WaitPolicy::Timeout(Duration::ZERO),
        );
        assert!(worker.is_none());
        metrics.allow_prepare.open();
        handle
            .expect("worker thread spawned")
            .join()
            .expect("worker thread exited cleanly");
        assert!(!metrics.leaked_polling.load(Ordering::SeqCst));
        assert_eq!(metrics.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ticks.total(), 0);
    }

    /// When the worker signals ready before cancel/timeout, it becomes the single active
    /// pacing source, feeds `DisplayPacer` with Choreographer ticks, and stops cleanly when dropped.
    #[test]
    fn kib_platform_async_lifetime_vsync_ready_before_cancel_leaves_single_source() {
        let metrics = Arc::new(FakeMetrics::new());
        let wake = FakeWake::new();
        let ticks = VsyncTicks::new();
        metrics.allow_prepare.open();
        let backend = FakeBackend {
            metrics: Arc::clone(&metrics),
            wake: wake.clone(),
            ticks: Arc::clone(&ticks),
            thread_id: 99,
            available: true,
            panic_in_prepare: false,
            poll_mode: FakePollMode::Blocking,
        };
        let (worker, handle) =
            start_worker_with_policy("test-vsync-ready", backend, WaitPolicy::WaitForReady);
        let worker = worker.expect("ready worker returns handle");
        assert_eq!(worker.thread_id(), Some(99));

        worker.set_active(true);
        // Pump enough deterministic ticks to establish the 60 Hz period estimate (MIN_PERIOD_SAMPLES = 4).
        for expected in 1..=6 {
            wake.wake();
            while ticks.total() < expected {
                std::thread::yield_now();
            }
        }
        assert!(metrics.post_calls.load(Ordering::SeqCst) >= 6);

        fn zero_clock() -> u64 {
            0
        }
        let mut pacer = DisplayPacer::new(Arc::clone(&ticks), PacingSource::Choreographer, zero_clock);
        pacer.skip_frame();
        let report = pacer.report(PacingMode::Auto);
        assert_eq!(report.source, PacingSource::Choreographer);
        assert!(report.ticks >= 6);
        let refresh = report.refresh_hz.expect("period estimated from worker ticks");
        assert!((refresh - 60.0).abs() < 0.2, "unexpected refresh_hz: {refresh}");

        let wakes_before_drop = wake.total_wakes();
        let ticks_before_drop = ticks.total();
        drop(worker);
        assert!(
            wake.total_wakes() > wakes_before_drop,
            "dropping VsyncWorker must wake the looper"
        );
        handle
            .expect("worker thread spawned")
            .join()
            .expect("worker thread exited cleanly after drop");
        assert_eq!(
            ticks.total(),
            ticks_before_drop,
            "stopped worker must not deliver ticks after drop"
        );
    }

    /// When preparation reports no platform choreographer (`None`), startup falls back
    /// immediately and the worker exits without polling.
    #[test]
    fn kib_platform_async_lifetime_vsync_null_instance_falls_back_cleanly() {
        let metrics = Arc::new(FakeMetrics::new());
        let wake = FakeWake::new();
        let ticks = VsyncTicks::new();
        metrics.allow_prepare.open();
        let backend = FakeBackend {
            metrics: Arc::clone(&metrics),
            wake,
            ticks: Arc::clone(&ticks),
            thread_id: 0,
            available: false,
            panic_in_prepare: false,
            poll_mode: FakePollMode::Bounded(4),
        };
        let (worker, handle) = start_worker_with_policy("test-vsync-null", backend, WaitPolicy::WaitForReady);
        assert!(worker.is_none());
        handle
            .expect("worker thread spawned")
            .join()
            .expect("worker thread exited cleanly");
        assert_eq!(metrics.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ticks.total(), 0);
    }

    /// If the worker thread panics during `prepare()`, the init drop guard wakes the
    /// caller immediately so startup falls back without hanging for the full timeout.
    #[test]
    fn kib_platform_async_lifetime_vsync_worker_panic_falls_back_immediately() {
        let metrics = Arc::new(FakeMetrics::new());
        let wake = FakeWake::new();
        let ticks = VsyncTicks::new();
        metrics.allow_prepare.open();
        let backend = FakeBackend {
            metrics: Arc::clone(&metrics),
            wake,
            ticks: Arc::clone(&ticks),
            thread_id: 0,
            available: true,
            panic_in_prepare: true,
            poll_mode: FakePollMode::Bounded(4),
        };
        let (worker, handle) =
            start_worker_with_policy("test-vsync-panic", backend, WaitPolicy::WaitForReady);
        assert!(worker.is_none());
        assert!(handle.expect("worker thread spawned").join().is_err());
        assert_eq!(metrics.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ticks.total(), 0);
    }
}
