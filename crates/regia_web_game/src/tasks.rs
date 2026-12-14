// SPDX-License-Identifier: MPL-2.0
//! The cooperative task queue of the browser host (spec 141 § 4, ADR-11334).
//!
//! The single browser build has one thread and an event loop it must hand back to after every turn, so
//! nothing here blocks: there is no `block_on`, no thread, no blocking channel wait and no clock read. A
//! [`TaskQueue`] owns boxed futures and polls each ready one at most once per [`TaskQueue::turn`], up to
//! a poll budget. A task finishes in two steps: its future completes with a value, then the queue
//! *installs* it by calling the task's install closure with the host's context (the game's `World`). A
//! cancelled task is dropped at the next turn without installing, even when its value is already
//! computed; a destroyed host closes the queue, so nothing installs afterwards.
//!
//! Browser callbacks (fetch, storage, timers) reach a task through a [`oneshot`] pair: the callback side
//! holds a [`CompletionPort`] and the task awaits the [`Completion`]. A port that delivers after its task
//! was cancelled, or after the queue closed, is refused and counted in [`LateCompletions`], a counter that
//! outlives the host so teardown tests can read it after the host is gone.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};

/// A boxed task future. Browser futures (promises) are not `Send`, so neither is this.
type TaskFuture<C> = Pin<Box<dyn Future<Output = Box<dyn FnOnce(&mut C)>>>>;

/// Wake flag of one task: set by its waker, cleared when the queue polls it.
#[derive(Debug, Default)]
struct WakeFlag(AtomicBool);

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

/// Cancels one task. Cloneable; cancelling twice is harmless.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A fresh, not-cancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation: the task is dropped at the next turn and never installs.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// True once [`CancelToken::cancel`] ran.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Counts completions refused because their task or host was already gone. Shared: it outlives the
/// queue and the host, so a test can read it after teardown.
#[derive(Clone, Debug, Default)]
pub struct LateCompletions(Arc<AtomicU64>);

impl LateCompletions {
    /// A zeroed counter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Refused completions so far.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    fn note(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

/// Why a [`CompletionPort::deliver`] was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The awaiting task was cancelled or dropped, or its queue was closed by host teardown.
    Closed,
    /// The port already delivered once.
    AlreadyDelivered,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("the awaiting task or its host is gone"),
            Self::AlreadyDelivered => f.write_str("this completion was already delivered"),
        }
    }
}

impl std::error::Error for Refused {}

#[derive(Debug)]
struct Slot<T> {
    value: Option<T>,
    delivered: bool,
    closed: bool,
    waker: Option<Waker>,
}

/// The callback side of a [`oneshot`]: a browser callback delivers one value through it.
#[derive(Debug)]
pub struct CompletionPort<T> {
    slot: Rc<RefCell<Slot<T>>>,
    late: LateCompletions,
}

/// The task side of a [`oneshot`]: a future that resolves to the delivered value.
#[derive(Debug)]
pub struct Completion<T> {
    slot: Rc<RefCell<Slot<T>>>,
}

/// A single-value completion channel between a browser callback and a task. Dropping the
/// [`Completion`] (task cancelled or host destroyed) closes it, and a later
/// [`CompletionPort::deliver`] is refused and counted in `late`.
#[must_use]
pub fn oneshot<T>(late: &LateCompletions) -> (CompletionPort<T>, Completion<T>) {
    let slot = Rc::new(RefCell::new(Slot {
        value: None,
        delivered: false,
        closed: false,
        waker: None,
    }));
    (
        CompletionPort {
            slot: slot.clone(),
            late: late.clone(),
        },
        Completion { slot },
    )
}

impl<T> CompletionPort<T> {
    /// Delivers the value and wakes the awaiting task. Refused (and counted as late) once the task side
    /// is gone; refused without counting when the port already delivered.
    pub fn deliver(&self, value: T) -> Result<(), Refused> {
        let mut slot = self.slot.borrow_mut();
        if slot.delivered {
            return Err(Refused::AlreadyDelivered);
        }
        if slot.closed {
            drop(slot);
            self.late.note();
            return Err(Refused::Closed);
        }
        slot.delivered = true;
        slot.value = Some(value);
        let waker = slot.waker.take();
        // Wake outside the borrow: a waker may poll the completion straight away.
        drop(slot);
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    /// True while a task still awaits this port.
    #[must_use]
    pub fn is_open(&self) -> bool {
        let slot = self.slot.borrow();
        !slot.closed && !slot.delivered
    }
}

impl<T> Future for Completion<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut slot = self.slot.borrow_mut();
        match slot.value.take() {
            Some(value) => Poll::Ready(value),
            None => {
                slot.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl<T> Drop for Completion<T> {
    fn drop(&mut self) {
        let mut slot = self.slot.borrow_mut();
        slot.closed = true;
        slot.waker = None;
    }
}

/// Resolves after returning `Pending` once and waking itself: a task awaits it between bounded work
/// units so the queue moves on to the next task and, at the end of the turn, back to the browser.
#[must_use]
pub fn yield_now() -> YieldNow {
    YieldNow { yielded: false }
}

/// The future of [`yield_now`].
#[derive(Debug)]
pub struct YieldNow {
    yielded: bool,
}

impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Identifies a spawned task within its queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub u64);

struct Entry<C> {
    id: TaskId,
    future: TaskFuture<C>,
    flag: Arc<WakeFlag>,
    waker: Waker,
    cancel: CancelToken,
}

/// What one [`TaskQueue::turn`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnReport {
    /// Futures polled this turn (at most the budget).
    pub polled: u32,
    /// Tasks whose value was installed this turn.
    pub installed: u32,
    /// Tasks dropped this turn because they were cancelled (including those whose value was ready).
    pub cancelled: u32,
    /// Tasks still queued after the turn.
    pub pending: u32,
}

/// Running totals of a [`TaskQueue`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueTotals {
    /// Tasks spawned.
    pub spawned: u64,
    /// Polls across all turns.
    pub polls: u64,
    /// Values installed.
    pub installed: u64,
    /// Tasks cancelled before installing.
    pub cancelled: u64,
    /// Turns run.
    pub turns: u64,
    /// Spawns refused because the queue was closed.
    pub refused_spawns: u64,
}

/// A bounded cooperative executor polled from the browser loop (see the module docs).
pub struct TaskQueue<C> {
    entries: VecDeque<Entry<C>>,
    next_id: u64,
    closed: bool,
    totals: QueueTotals,
    late: LateCompletions,
}

impl<C> std::fmt::Debug for TaskQueue<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskQueue")
            .field("pending", &self.entries.len())
            .field("closed", &self.closed)
            .field("totals", &self.totals)
            .finish()
    }
}

impl<C> Default for TaskQueue<C> {
    fn default() -> Self {
        Self::new(LateCompletions::new())
    }
}

/// A task the queue refused because it was closed (host torn down).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueClosed;

impl std::fmt::Display for QueueClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the task queue is closed (host torn down)")
    }
}

impl std::error::Error for QueueClosed {}

impl<C> TaskQueue<C> {
    /// An empty queue whose ports count late completions in `late`.
    #[must_use]
    pub fn new(late: LateCompletions) -> Self {
        Self {
            entries: VecDeque::new(),
            next_id: 0,
            closed: false,
            totals: QueueTotals::default(),
            late,
        }
    }

    /// The shared late-completion counter, for [`oneshot`].
    #[must_use]
    pub fn late_completions(&self) -> &LateCompletions {
        &self.late
    }

    /// Queues `work`; when it resolves to a value, the next turn hands it to `install` with the context,
    /// unless `cancel` was cancelled first. Refused once the queue is closed.
    pub fn spawn<T, F, I>(&mut self, cancel: CancelToken, work: F, install: I) -> Result<TaskId, QueueClosed>
    where
        T: 'static,
        F: Future<Output = T> + 'static,
        I: FnOnce(&mut C, T) + 'static,
        C: 'static,
    {
        if self.closed {
            self.totals.refused_spawns += 1;
            return Err(QueueClosed);
        }
        let id = TaskId(self.next_id);
        self.next_id += 1;
        let future: TaskFuture<C> = Box::pin(async move {
            let value = work.await;
            Box::new(move |context: &mut C| install(context, value)) as Box<dyn FnOnce(&mut C)>
        });
        let flag = Arc::new(WakeFlag(AtomicBool::new(true)));
        let waker = Waker::from(flag.clone());
        self.entries.push_back(Entry {
            id,
            future,
            flag,
            waker,
            cancel,
        });
        self.totals.spawned += 1;
        Ok(id)
    }

    /// One browser turn: drops cancelled tasks, then polls each woken task at most once, round robin,
    /// until `budget` polls ran, installing finished values into `context`. Returns at the budget even
    /// when more tasks are ready: they run first next turn.
    pub fn turn(&mut self, context: &mut C, budget: u32) -> TurnReport {
        let _span = tracing::trace_span!("web_task_turn").entered();
        let mut report = TurnReport::default();
        if self.closed {
            return report;
        }
        self.totals.turns += 1;
        // Dropping a cancelled future drops its `Completion`s, so their ports refuse late deliveries.
        let before = self.entries.len();
        self.entries.retain(|entry| !entry.cancel.is_cancelled());
        report.cancelled += u32::try_from(before - self.entries.len()).unwrap_or(u32::MAX);
        // Round robin: visited tasks move to the back, so tasks the budget did not reach go first next
        // turn and a small budget cannot starve them.
        for _ in 0..self.entries.len() {
            if report.polled >= budget {
                break;
            }
            let Some(mut entry) = self.entries.pop_front() else {
                break;
            };
            if !entry.flag.0.swap(false, Ordering::AcqRel) {
                self.entries.push_back(entry);
                continue;
            }
            report.polled += 1;
            let mut cx = Context::from_waker(&entry.waker);
            match entry.future.as_mut().poll(&mut cx) {
                Poll::Pending => self.entries.push_back(entry),
                Poll::Ready(install) => {
                    if entry.cancel.is_cancelled() {
                        report.cancelled += 1;
                    } else {
                        install(context);
                        report.installed += 1;
                    }
                }
            }
        }
        report.pending = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        self.totals.polls += u64::from(report.polled);
        self.totals.installed += u64::from(report.installed);
        self.totals.cancelled += u64::from(report.cancelled);
        report
    }

    /// Closes the queue for host teardown: every pending task is dropped without installing and later
    /// spawns are refused. Returns how many tasks were dropped.
    pub fn close(&mut self) -> usize {
        self.closed = true;
        let dropped = self.entries.len();
        self.totals.cancelled += dropped as u64;
        self.entries.clear();
        dropped
    }

    /// True after [`TaskQueue::close`].
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Tasks still queued.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.entries.len()
    }

    /// Ids of the queued tasks, in spawn order.
    #[must_use]
    pub fn pending_ids(&self) -> Vec<TaskId> {
        self.entries.iter().map(|entry| entry.id).collect()
    }

    /// Running totals.
    #[must_use]
    pub fn totals(&self) -> QueueTotals {
        self.totals
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_waiting_on_a_port_is_not_polled_until_the_port_delivers() {
        let mut queue = TaskQueue::<Vec<u32>>::default();
        let (port, completion) = oneshot::<u32>(queue.late_completions());
        let spawned = queue.spawn(CancelToken::new(), completion, |out: &mut Vec<u32>, v| {
            out.push(v)
        });
        assert_eq!(spawned, Ok(TaskId(0)));
        let mut out = Vec::new();
        assert_eq!(queue.turn(&mut out, 8).polled, 1);
        // Not woken: the next turns poll nothing.
        assert_eq!(queue.turn(&mut out, 8).polled, 0);
        assert_eq!(queue.turn(&mut out, 8).polled, 0);
        assert_eq!(port.deliver(7), Ok(()));
        let report = queue.turn(&mut out, 8);
        assert_eq!((report.polled, report.installed), (1, 1));
        assert_eq!(out, vec![7]);
        assert_eq!(port.deliver(8), Err(Refused::AlreadyDelivered));
        assert_eq!(queue.late_completions().count(), 0);
    }

    #[test]
    fn closing_the_queue_refuses_spawns_and_late_ports() {
        let mut queue = TaskQueue::<u32>::default();
        let (port, completion) = oneshot::<u32>(queue.late_completions());
        let spawned = queue.spawn(CancelToken::new(), completion, |sum: &mut u32, v| *sum += v);
        assert!(spawned.is_ok());
        assert_eq!(queue.close(), 1);
        assert!(!port.is_open());
        assert_eq!(port.deliver(5), Err(Refused::Closed));
        assert_eq!(queue.late_completions().count(), 1);
        let mut sum = 0;
        assert_eq!(queue.turn(&mut sum, 8), TurnReport::default());
        assert_eq!(
            queue.spawn(CancelToken::new(), async { 1u32 }, |sum: &mut u32, v| *sum += v),
            Err(QueueClosed)
        );
        assert_eq!(queue.totals().refused_spawns, 1);
        assert_eq!(sum, 0);
    }
}
