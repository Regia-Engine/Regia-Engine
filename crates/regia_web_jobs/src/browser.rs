// SPDX-License-Identifier: MPL-2.0
//! The threaded artifact's Web Worker executor (wasm32 with `+atomics` only).
//!
//! Main thread: [`WorkerExecutor::spawn`] starts module workers from the generated worker resource
//! ([`crate::resources::WORKER_TEMPLATE`]) and posts each `[module, memory]`; workers instantiate the same
//! module on the same shared memory and answer `ready` or `fail`. A job is parked in a fixed cell table in
//! shared memory and only the cell index crosses `postMessage`; the worker takes the job out of its cell and
//! runs it. The main thread never blocks: it claims cells with a compare-exchange and fills them with
//! `try_lock`, reads bootstrap state from message callbacks, and never calls `Atomics.wait`. Workers idle in
//! their event loop rather than waiting on memory.
//!
//! A job that traps its worker's instance (panic=abort `unreachable`, or any throw out of the run export) is
//! caught by the worker module, which answers `fault` and closes without running its thread destructors (a
//! trapped thread's Rust state is not trusted; its stack and TLS stay allocated). The main thread then
//! retires that worker: the job it was running finishes as [`crate::JobError::Faulted`], jobs still parked
//! for it go back to the queue, and later jobs go to the remaining workers (or run on the main thread once
//! every worker retired), so installation order never stalls behind a faulted job. A worker of a ready pool
//! that raises an `error` event is retired the same way.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

use crate::jobs::{Executor, JobSlot, worker_pool_shut_down};

/// Jobs parked for workers at once; more wait in the executor until a cell frees.
pub const CELLS: usize = 64;

struct Cell {
    busy: AtomicBool,
    slot: Mutex<Option<Arc<JobSlot>>>,
}

static TABLE: [Cell; CELLS] = [const {
    Cell {
        busy: AtomicBool::new(false),
        slot: Mutex::new(None),
    }
}; CELLS];

/// Free `cell` if `slot` is still parked in it. Its worker must be gone; the lock is then uncontended, unless
/// that worker died holding it, and such a cell stays taken because nobody can use it again.
fn unpark(cell: usize, slot: &Arc<JobSlot>) {
    if let Some(c) = TABLE.get(cell)
        && let Ok(mut g) = c.slot.try_lock()
        && g.as_ref().is_some_and(|s| Arc::ptr_eq(s, slot))
    {
        *g = None;
        c.busy.store(false, Ordering::Release);
    }
}

/// Worker side: run the job parked in `cell`, as executor `worker`. Called by the generated worker module.
#[wasm_bindgen]
pub fn regia_web_jobs_worker_run(cell: u32, worker: u32) {
    let Some(c) = usize::try_from(cell).ok().and_then(|i| TABLE.get(i)) else {
        return;
    };
    // Workers may block on this lock; the main thread only ever try-locks it.
    let slot = c.slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    c.busy.store(false, Ordering::Release);
    if let Some(slot) = slot {
        slot.run(worker);
    }
}

/// The pool's bootstrap state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bootstrap {
    /// Some workers have not answered yet.
    Starting,
    /// Every worker instantiated the shared module.
    Ready,
    /// A worker failed before every worker was ready.
    Failed,
}

#[derive(Default)]
struct PoolState {
    ready: u32,
    closed: u32,
    faulted: u32,
    failed: bool,
    failure: Option<String>,
    fault: Option<String>,
    /// Workers in the pool.
    total: u32,
    /// Workers that gave their last answer (`closed`, or a fault): each counts once, whatever it sends later.
    gone: Vec<usize>,
    /// Workers that faulted and are not retired yet (indices into `WorkerExecutor::workers`).
    to_retire: Vec<usize>,
}

impl PoolState {
    /// Whether this is `worker`'s last answer: true the first time.
    fn last_answer(&mut self, worker: usize) -> bool {
        let first = !self.gone.contains(&worker);
        if first {
            self.gone.push(worker);
        }
        first
    }

    /// `worker` can run no more jobs.
    fn faulted(&mut self, worker: usize, why: Option<String>) {
        if self.last_answer(worker) {
            self.faulted += 1;
            self.to_retire.push(worker);
            self.fault = self.fault.take().or(why);
        }
    }

    /// `worker` broke outside a job. While the pool starts that fails the pool, and the page can still fall
    /// back to the single artifact; once it is ready the page is committed to it, so only the worker goes.
    fn broke(&mut self, worker: usize, why: Option<String>) {
        if self.total > 0 && self.ready >= self.total {
            self.faulted(worker, why);
        } else {
            self.failed = true;
            self.failure = self.failure.take().or(why);
        }
    }
}

/// Jobs the main thread runs per pump once every worker retired after faults.
const MAIN_JOBS_PER_PUMP: usize = 4;

/// Counters for reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct PoolCounters {
    /// Workers created.
    pub spawned: u32,
    /// Workers that answered `ready`.
    pub ready: u32,
    /// Workers that destroyed their thread state and answered `closed`.
    pub closed: u32,
    /// Workers terminated by the main thread.
    pub terminated: u32,
    /// Workers retired because a job trapped their instance (they answer `fault`, not `closed`) or because
    /// they raised an `error` event after the pool was ready.
    pub faulted: u32,
    /// Jobs posted to workers.
    pub posted: u64,
}

/// Runs jobs on Web Workers sharing this module's memory.
pub struct WorkerExecutor {
    workers: Vec<web_sys::Worker>,
    _on_message: Vec<Closure<dyn FnMut(web_sys::MessageEvent)>>,
    _on_error: Vec<Closure<dyn FnMut(web_sys::Event)>>,
    state: Rc<RefCell<PoolState>>,
    pending: VecDeque<Arc<JobSlot>>,
    /// Per worker: false once retired after a fault.
    live: Vec<bool>,
    /// Jobs posted and not seen finished: (worker, cell, job).
    posted: Vec<(usize, usize, Arc<JobSlot>)>,
    next: usize,
    counters: PoolCounters,
    shutting_down: bool,
}

impl WorkerExecutor {
    /// Start `n` (at least one) module workers from `worker_url` and post them the module and memory.
    pub fn spawn(worker_url: &str, n: u32) -> Result<Self, JsValue> {
        let state = Rc::new(RefCell::new(PoolState {
            total: n.max(1),
            ..PoolState::default()
        }));
        let opts = web_sys::WorkerOptions::new();
        opts.set_type(web_sys::WorkerType::Module);
        let mut ex = WorkerExecutor {
            workers: Vec::new(),
            _on_message: Vec::new(),
            _on_error: Vec::new(),
            state: Rc::clone(&state),
            pending: VecDeque::new(),
            live: Vec::new(),
            posted: Vec::new(),
            next: 0,
            counters: PoolCounters::default(),
            shutting_down: false,
        };
        for index in 0..n.max(1) as usize {
            let w = web_sys::Worker::new_with_options(worker_url, &opts)?;
            let st = Rc::clone(&state);
            let on_message =
                Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
                    let msg = js_sys::Array::from(&e.data());
                    let mut s = st.borrow_mut();
                    match msg.get(0).as_string().as_deref() {
                        Some("ready") => s.ready += 1,
                        Some("closed") => {
                            if s.last_answer(index) {
                                s.closed += 1;
                            }
                        }
                        Some("fault") => s.faulted(index, msg.get(1).as_string()),
                        _ => s.broke(index, msg.get(1).as_string()),
                    }
                });
            let st = Rc::clone(&state);
            let on_error = Closure::<dyn FnMut(web_sys::Event)>::new(move |_e: web_sys::Event| {
                st.borrow_mut()
                    .broke(index, Some("worker error event".to_owned()));
            });
            w.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
            w.set_onerror(Some(on_error.as_ref().unchecked_ref()));
            ex.counters.spawned += 1;
            let init = js_sys::Array::of2(&wasm_bindgen::module(), &wasm_bindgen::memory());
            ex.workers.push(w);
            ex.live.push(true);
            ex._on_message.push(on_message);
            ex._on_error.push(on_error);
            if let Some(w) = ex.workers.last() {
                w.post_message(&init)?;
            }
        }
        Ok(ex)
    }

    /// Where bootstrap is.
    pub fn bootstrap(&self) -> Bootstrap {
        let s = self.state.borrow();
        if s.failed {
            Bootstrap::Failed
        } else if s.ready >= self.counters.spawned {
            Bootstrap::Ready
        } else {
            Bootstrap::Starting
        }
    }

    /// The first failure message a worker reported.
    pub fn failure(&self) -> Option<String> {
        self.state.borrow().failure.clone()
    }

    /// The first fault that retired a worker (the text of the trap, or that it raised an `error` event).
    pub fn fault(&self) -> Option<String> {
        self.state.borrow().fault.clone()
    }

    /// Ask every worker to destroy its thread state and close (orderly shutdown; poll [`Self::closed`]).
    pub fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        for w in &self.workers {
            let _ = w.post_message(&JsValue::from_str("shutdown"));
        }
    }

    /// True once [`Self::begin_shutdown`] ran and every spawned worker gave its last answer (`closed`, or
    /// `fault` for a retired worker), or the pool failed. False before shutdown and while workers still
    /// bootstrap: a worker asked to shut down mid-bootstrap finishes instantiating, destroys its thread state,
    /// then answers.
    pub fn closed(&self) -> bool {
        let s = self.state.borrow();
        worker_pool_shut_down(
            self.shutting_down,
            self.counters.spawned,
            s.closed,
            s.faulted,
            s.failed,
        )
    }

    /// Terminate every worker now (after an orderly shutdown, or at once after a failed bootstrap). Jobs
    /// parked for them that they did not take never run; their cells are free again for a later pool of
    /// this module.
    pub fn terminate(&mut self) -> u32 {
        for w in self.workers.drain(..) {
            w.terminate();
            self.counters.terminated += 1;
        }
        for (_, cell, slot) in self.posted.drain(..) {
            unpark(cell, &slot);
        }
        self.counters.terminated
    }

    /// Counters.
    pub fn counters(&self) -> PoolCounters {
        let s = self.state.borrow();
        PoolCounters {
            ready: s.ready,
            closed: s.closed,
            faulted: s.faulted,
            ..self.counters
        }
    }

    /// Retire workers that faulted: the job each was running finishes as faulted, and jobs still parked for it
    /// go back to the front of the queue in submission order. A worker that posted `fault` closed itself in the
    /// same task; one that raised an `error` event may live on, so it is terminated first and takes no more
    /// cells either way.
    fn retire_faulted(&mut self) {
        let retired = std::mem::take(&mut self.state.borrow_mut().to_retire);
        for worker in retired {
            if let Some(l) = self.live.get_mut(worker) {
                *l = false;
            }
            if let Some(w) = self.workers.get(worker) {
                w.terminate();
            }
            let mut back = Vec::new();
            self.posted.retain(|(w, cell, slot)| {
                if *w != worker {
                    return true;
                }
                // Finished on that worker, or the job it trapped on (still running: faulted now).
                if slot.finished() || slot.fault() {
                    return false;
                }
                // Still queued: parked in its cell and never taken. Run the job elsewhere.
                unpark(*cell, slot);
                back.push(Arc::clone(slot));
                false
            });
            back.sort_by_key(|s| s.seq());
            for slot in back.into_iter().rev() {
                self.pending.push_front(slot);
            }
        }
    }

    fn post_pending(&mut self) {
        self.retire_faulted();
        self.posted.retain(|(_, _, s)| !s.finished());
        if self.shutting_down || self.workers.is_empty() || self.bootstrap() != Bootstrap::Ready {
            return;
        }
        if !self.live.iter().any(|&l| l) {
            // Every worker retired after faults: finish the remaining jobs here so installation never stalls.
            let mut ran = 0;
            while ran < MAIN_JOBS_PER_PUMP
                && let Some(slot) = self.pending.pop_front()
            {
                if !slot.is_cancelled() {
                    slot.run(0);
                    ran += 1;
                }
            }
            return;
        }
        while let Some(slot) = self.pending.pop_front() {
            if slot.is_cancelled() {
                continue;
            }
            let n = self.workers.len();
            let Some(worker) = (0..n)
                .map(|k| (self.next + k) % n)
                .find(|&w| self.live.get(w).copied().unwrap_or(false))
            else {
                self.pending.push_front(slot);
                return;
            };
            let Some((i, cell)) = TABLE.iter().enumerate().find(|(_, c)| {
                c.busy
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            }) else {
                self.pending.push_front(slot);
                return;
            };
            match cell.slot.try_lock() {
                Ok(mut g) => *g = Some(Arc::clone(&slot)),
                Err(_) => {
                    cell.busy.store(false, Ordering::Release);
                    self.pending.push_front(slot);
                    return;
                }
            }
            self.next = worker + 1;
            let msg = js_sys::Array::of2(&JsValue::from(i as u32), &JsValue::from(worker as u32 + 1));
            if self.workers[worker].post_message(&msg).is_err() {
                // Take the job back (uncontended: no worker was told about this cell).
                if let Ok(mut g) = cell.slot.try_lock()
                    && let Some(slot) = g.take()
                {
                    self.pending.push_front(slot);
                }
                cell.busy.store(false, Ordering::Release);
                return;
            }
            self.counters.posted += 1;
            self.posted.push((worker, i, slot));
        }
    }
}

impl Executor for WorkerExecutor {
    fn dispatch(&mut self, slot: Arc<JobSlot>) {
        self.pending.push_back(slot);
        self.post_pending();
    }

    fn pump(&mut self) {
        self.post_pending();
    }
}

impl Drop for WorkerExecutor {
    fn drop(&mut self) {
        self.terminate();
    }
}
