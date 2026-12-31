// SPDX-License-Identifier: MPL-2.0
//! Parts of the iOS backend that need no iOS, kept here so the host tests cover them.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use crate::error::lock;
use crate::limit::Limit;
use crate::mdns::Announced;

/// Longest time of one whole Bonjour search: browse, resolve and reachability together.
const SEARCH_TIME: Duration = Duration::from_secs(10);
/// Services one search looks at. The rest are left out, so a peer that announces thousands costs
/// no memory.
pub(crate) const MAX_SERVICES: usize = 32;
/// Longest step between two looks at the cancel flag.
pub(crate) const SEARCH_STEP: Duration = Duration::from_millis(250);

/// A value that a C callback changes while its owner waits and looks at it.
///
/// The callback gets a shared reference made from the context pointer, and so does the owner.
/// Two `&mut` or a `&mut` beside a `&` to the same value would be undefined behaviour, and would
/// allow the compiler to read the value once before the wait and never again.
pub(crate) struct CallbackSlot<T>(RefCell<T>);

impl<T> CallbackSlot<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    /// The context pointer to register. It is good for as long as this slot is borrowed or owned
    /// in one place.
    pub(crate) fn context(&self) -> *mut c_void {
        (&raw const *self).cast_mut().cast()
    }

    /// Changes the value. A callback that runs while the owner reads changes nothing: a panic
    /// must not leave a C callback.
    pub(crate) fn update(&self, change: impl FnOnce(&mut T)) {
        if let Ok(mut value) = self.0.try_borrow_mut() {
            change(&mut value);
        }
    }

    /// Looks at the value.
    pub(crate) fn read<R>(&self, look: impl FnOnce(&T) -> R) -> R {
        look(&self.0.borrow())
    }

    pub(crate) fn into_inner(self) -> T {
        self.0.into_inner()
    }
}

/// The limit of one whole Bonjour search.
pub(crate) fn search_limit(cancel: &AtomicBool) -> Limit<'_> {
    Limit::new(cancel, SEARCH_TIME, SEARCH_TIME, 1)
}

/// Resolves `services` and picks the newest one that `reachable` accepts, or the newest one when
/// none answers. A stale record of an earlier session must not hide a live server.
///
/// At the deadline it picks from what it has. A cancel finds nothing.
pub(crate) fn pick_newest<S>(
    services: &[S],
    limit: &Limit<'_>,
    mut resolve: impl FnMut(&S) -> Option<Announced>,
    mut reachable: impl FnMut(&Announced) -> bool,
) -> Option<Announced> {
    let mut hits: Vec<Announced> = services
        .iter()
        .take(MAX_SERVICES)
        .take_while(|_| limit.check().is_ok())
        .filter_map(&mut resolve)
        .collect();
    hits.sort_by_key(|hit| std::cmp::Reverse(hit.expiry_unix));
    let live = hits
        .iter()
        .take_while(|_| limit.check().is_ok())
        .position(&mut reachable);
    if matches!(limit.check(), Err(crate::HandoffError::Cancelled)) {
        return None;
    }
    hits.into_iter().nth(live.unwrap_or(0))
}

/// Runs a call that has no time limit of its own on a thread of its own, and waits for it no
/// longer than `most` or `limit` allow. A late result is dropped.
pub(crate) fn wait_for_call<T: Send + 'static>(
    limit: &Limit<'_>,
    most: Duration,
    call: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("regia-handoff-lookup".to_string())
        .spawn(move || {
            let _ = tx.send(call());
        })
        .ok()?;
    let mut left = most;
    loop {
        let step = limit.at_most(left.min(SEARCH_STEP));
        if step.is_zero() {
            return None;
        }
        match rx.recv_timeout(step) {
            Ok(value) => return Some(value),
            Err(mpsc::RecvTimeoutError::Timeout) => left = left.saturating_sub(step),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Runs imports one after another on one worker thread.
///
/// The OS hands files over on the UI thread, and a large copy there would stop the app until the
/// watchdog ends it. One worker also keeps two drains of the staging directory from taking the
/// same file.
pub(crate) struct ImportQueue(Mutex<Option<mpsc::Sender<Job>>>);

impl ImportQueue {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// Queues `job`. `false` when no worker thread could start; the job is dropped then.
    pub(crate) fn run(&self, job: impl FnOnce() + Send + 'static) -> bool {
        let mut worker = lock(&self.0);
        if worker.is_none() {
            let (tx, rx) = mpsc::channel::<Job>();
            let spawned = std::thread::Builder::new()
                .name("regia-handoff-inbound".to_string())
                .spawn(move || {
                    for job in rx {
                        // The game's callback runs in here. Its panic must not end the worker.
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                            tracing::error!(target: "regia_handoff", "an inbound import panicked");
                        }
                    }
                });
            if spawned.is_err() {
                return false;
            }
            *worker = Some(tx);
        }
        worker.as_ref().is_some_and(|tx| tx.send(Box::new(job)).is_ok())
    }
}

/// The one scan that may run at a time: the caller's callback, and the camera view once it exists.
///
/// Every scan has a ticket. Work that is still on its way for a finished scan holds an old ticket
/// and cannot touch the next one.
pub(crate) struct ScanSlot<C, V>(Mutex<ScanState<C, V>>);

struct ScanState<C, V> {
    last_ticket: u64,
    active: Option<ActiveScan<C, V>>,
}

struct ActiveScan<C, V> {
    ticket: u64,
    callback: C,
    view: Option<V>,
}

impl<C, V> ScanSlot<C, V> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(ScanState {
            last_ticket: 0,
            active: None,
        }))
    }

    /// Starts a scan and returns its ticket, or gives `callback` back when one is running.
    pub(crate) fn claim(&self, callback: C) -> Result<u64, C> {
        let mut state = lock(&self.0);
        if state.active.is_some() {
            return Err(callback);
        }
        state.last_ticket += 1;
        let ticket = state.last_ticket;
        state.active = Some(ActiveScan {
            ticket,
            callback,
            view: None,
        });
        Ok(ticket)
    }

    /// Stores the camera view of scan `ticket`. `false` when that scan is over; `view` is dropped.
    pub(crate) fn show(&self, ticket: u64, view: V) -> bool {
        let mut state = lock(&self.0);
        let Some(active) = state.active.as_mut().filter(|active| active.ticket == ticket) else {
            return false;
        };
        active.view = Some(view);
        true
    }

    /// Ends scan `ticket` and hands out what it held. `None` when it is over already.
    pub(crate) fn finish(&self, ticket: u64) -> Option<(C, Option<V>)> {
        let ended = lock(&self.0).active.take_if(|active| active.ticket == ticket)?;
        Some((ended.callback, ended.view))
    }

    /// The running scan's ticket, when its view is up and `lost` says it is no longer on screen.
    pub(crate) fn lost_view(&self, lost: impl FnOnce(&V) -> bool) -> Option<u64> {
        let state = lock(&self.0);
        let active = state.active.as_ref()?;
        active.view.as_ref().is_some_and(lost).then_some(active.ticket)
    }

    fn is_current(&self, ticket: u64) -> bool {
        lock(&self.0)
            .active
            .as_ref()
            .is_some_and(|active| active.ticket == ticket)
    }

    /// Runs the slow `start` of scan `ticket`, and `stop` after it when the scan ended meanwhile.
    ///
    /// Whoever finishes a scan stops its camera too. That stop does nothing when it comes before
    /// `start`, and the camera would stay on.
    pub(crate) fn run_while_current(&self, ticket: u64, start: impl FnOnce(), stop: impl FnOnce()) {
        if self.is_current(ticket) {
            start();
            if !self.is_current(ticket) {
                stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_callback_changes_the_slot_its_owner_is_waiting_on() {
        let slot = CallbackSlot::new(Vec::<u32>::new());
        assert_eq!(slot.context() as usize, (&raw const slot) as usize);
        let done = || slot.read(|list| list.len() >= 3);
        let mut calls = 0;
        while !done() {
            slot.update(|list| list.push(calls));
            calls += 1;
        }
        slot.read(|list| {
            assert_eq!(list, &[0, 1, 2]);
            slot.update(|list| list.push(9));
        });
        assert_eq!(slot.into_inner(), [0, 1, 2]);
    }

    fn service(expiry_unix: u64) -> Announced {
        Announced {
            game_id: "sample.game".to_string(),
            manifest_path: "/manifest".to_string(),
            expiry_unix,
            addresses: vec!["127.0.0.1".to_string()],
            port: 1,
        }
    }

    fn short(cancel: &AtomicBool) -> Limit<'_> {
        Limit::new(cancel, Duration::from_millis(300), Duration::from_secs(60), 1)
    }

    #[test]
    fn a_search_among_many_silent_services_ends_at_its_deadline() {
        let cancel = AtomicBool::new(false);
        let services: Vec<u64> = (0..1000).collect();
        let started = Instant::now();
        let found = pick_newest(
            &services,
            &short(&cancel),
            |expiry| {
                std::thread::sleep(Duration::from_millis(50));
                (*expiry == 0).then(|| service(7))
            },
            |_| false,
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            found.map(|hit| hit.expiry_unix),
            Some(7),
            "a hit before the deadline counts"
        );
    }

    #[test]
    fn a_search_prefers_the_newest_service_that_answers() {
        let cancel = AtomicBool::new(false);
        let pick = |live: &dyn Fn(u64) -> bool| {
            pick_newest(
                &[3, 9, 5],
                &search_limit(&cancel),
                |expiry| Some(service(*expiry)),
                |hit| live(hit.expiry_unix),
            )
            .map(|hit| hit.expiry_unix)
        };
        assert_eq!(pick(&|expiry| expiry < 9), Some(5));
        assert_eq!(pick(&|_| false), Some(9));
        cancel.store(true, Ordering::Release);
        assert_eq!(pick(&|_| true), None);
    }

    #[test]
    fn a_call_without_a_time_limit_does_not_hold_the_search() {
        let cancel = AtomicBool::new(false);
        let slow = || std::thread::sleep(Duration::from_secs(20));
        let started = Instant::now();
        assert!(wait_for_call(&short(&cancel), Duration::from_secs(60), slow).is_none());
        assert!(wait_for_call(&search_limit(&cancel), Duration::from_millis(100), slow).is_none());
        assert_eq!(
            wait_for_call(&search_limit(&cancel), Duration::from_secs(5), || 4),
            Some(4)
        );
        cancel.store(true, Ordering::Release);
        assert!(wait_for_call(&search_limit(&cancel), Duration::from_secs(60), slow).is_none());
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn imports_run_in_order_on_one_thread_that_is_not_the_callers() {
        static QUEUE: ImportQueue = ImportQueue::new();
        let (tx, rx) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let first = tx.clone();
        // The first job waits for the caller, so `run` returns before any import is done.
        assert!(QUEUE.run(move || {
            let _ = gate.recv();
            let _ = first.send((0, std::thread::current().id()));
        }));
        assert!(QUEUE.run(|| std::panic::resume_unwind(Box::new("callback"))));
        for index in 1..20 {
            let tx = tx.clone();
            assert!(QUEUE.run(move || {
                let _ = tx.send((index, std::thread::current().id()));
            }));
        }
        assert!(rx.try_recv().is_err());
        assert!(release.send(()).is_ok());
        drop(tx);
        let mut ran = Vec::new();
        while let Ok(item) = rx.recv_timeout(Duration::from_secs(10)) {
            ran.push(item);
        }
        assert_eq!(
            ran.iter().map(|item| item.0).collect::<Vec<_>>(),
            (0..20).collect::<Vec<_>>()
        );
        assert!(ran.iter().all(|item| item.1 == ran[0].1));
        assert_ne!(ran[0].1, std::thread::current().id());
    }

    #[test]
    fn a_second_scan_does_not_disturb_the_running_one() {
        let slot = ScanSlot::<&str, &str>::new();
        let first = slot.claim("first");
        assert_eq!(first, Ok(1));
        assert_eq!(slot.claim("second"), Err("second"));
        assert!(slot.show(1, "first view"));
        assert_eq!(slot.claim("second"), Err("second"));
        assert_eq!(slot.finish(1), Some(("first", Some("first view"))));
        assert_eq!(slot.finish(1), None);

        assert_eq!(slot.claim("second"), Ok(2));
        assert_eq!(slot.finish(1), None, "a late result of the first scan");
        assert!(!slot.show(1, "late view"));
        assert_eq!(slot.finish(2), Some(("second", None)));
    }

    #[test]
    fn a_view_that_left_the_screen_does_not_block_the_next_scan() {
        let slot = ScanSlot::<(), bool>::new();
        assert_eq!(slot.lost_view(|_| true), None);
        assert_eq!(slot.claim(()), Ok(1));
        assert_eq!(
            slot.lost_view(|_| true),
            None,
            "still waiting for the camera permission"
        );
        assert!(slot.show(1, true));
        assert_eq!(slot.lost_view(|on_screen| !on_screen), None);
        assert_eq!(slot.lost_view(|on_screen| *on_screen), Some(1));
    }

    #[test]
    fn a_camera_never_keeps_running_after_its_scan_ended() {
        for cancel_at in 0..3 {
            let slot = ScanSlot::<(), ()>::new();
            let running = std::cell::Cell::new(false);
            assert_eq!(slot.claim(()), Ok(1));
            let cancel = |now: u32| {
                if now == cancel_at && slot.finish(1).is_some() {
                    running.set(false);
                }
            };
            cancel(0);
            slot.run_while_current(
                1,
                || {
                    cancel(1);
                    running.set(true);
                },
                || running.set(false),
            );
            cancel(2);
            assert!(!running.get(), "cancelled at step {cancel_at}");
        }
    }
}
