// SPDX-License-Identifier: MPL-2.0
//! Process-wide device-lost listeners: CPU-only work that runs inside the device-lost callback,
//! before the render plugin recovers or exits (ADR-16867).

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use regia_core::clock::Instant;

use super::DeviceLostInfo;

/// The time all [`on_device_lost`] listeners together may take. A longer batch logs a warning.
/// It is not cut off here: a batch that never returns is ended by the exit watchdog, 15 s after
/// the loss, with [`DeviceLostInfo::exit_code`].
pub const DEVICE_LOST_LISTENER_BUDGET: Duration = Duration::from_secs(2);

type Listener = Arc<dyn Fn(&DeviceLostInfo) + Send + Sync>;

static LISTENERS: Registry = Registry::new();

thread_local! {
    /// Set while this thread runs a listener whose panic [`Batch::call_all`] catches.
    static CATCHING: Cell<bool> = const { Cell::new(false) };
}

/// Registers `listener` for the whole process: it runs once per device loss, synchronously inside
/// the device-lost callback, before the render plugin recovers the device
/// ([`crate::DeviceRecovery`]) or runs [`crate::DeviceLostHooks`] and exits. Listeners run in
/// registration order. The listener is registered until the returned handle is dropped or
/// [`ListenerHandle::remove`] is called.
///
/// Use it to write unsaved state to disk in a host that embeds Regia. The rules:
///
/// - **CPU only.** The device is dead and wgpu is inside its callback: make no wgpu call.
/// - **Bounded.** All listeners share [`DEVICE_LOST_LISTENER_BUDGET`] (2 s). If one never returns,
///   the exit watchdog ends the process 15 s after the loss with the device-lost exit code.
/// - **Any thread.** The callback runs on whichever thread polled the device. There is no `World`:
///   share what must be saved through an `Arc`, and prefer `try_lock`, since the interrupted
///   thread may hold the lock.
/// - **A panic is caught** and logged, and the next listener runs. Builds with `panic = "abort"`
///   (the `shipping` profile) cannot catch it: there the process ends at the panic.
///
/// A window surface that cannot be created ([`super::SURFACE_UNAVAILABLE`]) also ends the app and
/// runs the listeners. A loss before the registration does not: check [`super::device_lost`]
/// after registering.
///
/// Regia owns the device-lost hook. Do not call `wgpu::Device::set_device_lost_callback` on a
/// Regia device; see [`super::install_device_hooks`].
///
/// ```
/// use std::sync::{Arc, Mutex};
///
/// let document = Arc::new(Mutex::new(String::from("unsaved")));
/// let handle = regia_render::gpu_health::on_device_lost({
///     let document = document.clone();
///     move |info| {
///         if let Ok(text) = document.try_lock() {
///             let path = std::env::temp_dir().join("recovered.txt");
///             if let Err(err) = std::fs::write(&path, text.as_str()) {
///                 eprintln!("{}: cannot save: {err}", info.kind());
///             }
///         }
///     }
/// });
/// // Keep `handle` for as long as the document is open.
/// handle.remove();
/// ```
pub fn on_device_lost(listener: impl Fn(&DeviceLostInfo) + Send + Sync + 'static) -> ListenerHandle {
    LISTENERS.add(Arc::new(listener))
}

/// How many [`on_device_lost`] listeners are registered now.
#[must_use]
pub fn device_lost_listener_count() -> usize {
    LISTENERS.entries().len()
}

/// Whether this thread is inside an [`on_device_lost`] listener whose panic will be caught. The
/// crash-bundle panic hook writes no bundle then: the process goes on, and the bundle that
/// follows describes the device loss.
#[must_use]
pub fn catching_listener_panic() -> bool {
    cfg!(panic = "unwind") && CATCHING.try_with(Cell::get).unwrap_or(false)
}

/// Keeps an [`on_device_lost`] listener registered; dropping it unregisters the listener.
///
/// A listener unregistered while a loss is being handled does not start any more, but one that is
/// already running on another thread finishes.
#[must_use = "dropping the handle unregisters the listener"]
#[derive(Debug)]
pub struct ListenerHandle {
    registry: &'static Registry,
    id: u64,
}

impl ListenerHandle {
    /// Unregisters the listener (the same as dropping the handle).
    pub fn remove(self) {
        drop(self);
    }
}

impl Drop for ListenerHandle {
    fn drop(&mut self) {
        self.registry.remove(self.id);
    }
}

/// Whether a batch of listeners is running, on any thread. The frame thread neither recovers nor
/// exits until it is done.
pub(crate) fn listeners_running() -> bool {
    LISTENERS.running.load(Ordering::Acquire) > 0
}

/// Announces a batch, before the loss is published, so that a frame thread that sees the loss
/// also sees [`listeners_running`]. `None` without listeners.
pub(super) fn begin_batch() -> Option<Batch> {
    LISTENERS.begin()
}

struct Registry {
    next_id: AtomicU64,
    running: AtomicUsize,
    entries: Mutex<Vec<(u64, Listener)>>,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry").finish_non_exhaustive()
    }
}

impl Registry {
    const fn new() -> Self {
        Self {
            next_id: AtomicU64::new(0),
            running: AtomicUsize::new(0),
            entries: Mutex::new(Vec::new()),
        }
    }

    fn entries(&self) -> MutexGuard<'_, Vec<(u64, Listener)>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&'static self, listener: Listener) -> ListenerHandle {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.entries().push((id, listener));
        ListenerHandle { registry: self, id }
    }

    fn remove(&self, id: u64) {
        let removed = {
            let mut entries = self.entries();
            entries
                .iter()
                .position(|(entry, _)| *entry == id)
                .map(|at| entries.remove(at))
        };
        // Dropped after the lock is released: what the closure owns may use this API in its `Drop`.
        drop(removed);
    }

    fn begin(&'static self) -> Option<Batch> {
        let ids: Vec<u64> = self.entries().iter().map(|(id, _)| *id).collect();
        if ids.is_empty() {
            return None;
        }
        self.running.fetch_add(1, Ordering::AcqRel);
        Some(Batch { registry: self, ids })
    }

    /// The listener `id`, unless it was unregistered.
    fn get(&self, id: u64) -> Option<Listener> {
        self.entries()
            .iter()
            .find(|(entry, _)| *entry == id)
            .map(|(_, listener)| listener.clone())
    }
}

/// One loss's listeners. Dropping it ends [`listeners_running`].
pub(super) struct Batch {
    registry: &'static Registry,
    ids: Vec<u64>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.registry.running.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Batch {
    /// Runs the listeners under the exit watchdog.
    pub(super) fn run(self, info: &DeviceLostInfo) {
        // The render plugin arms its own watchdog only once the listeners are done.
        let watchdog = regia_platform::arm_exit_watchdog(
            crate::surface::DEVICE_LOST_EXIT_WATCHDOG,
            i32::from(info.exit_code()),
        );
        let started = Instant::now();
        self.call_all(info);
        let took = started.elapsed();
        watchdog.disarm();
        if took > DEVICE_LOST_LISTENER_BUDGET {
            tracing::warn!(
                target: "regia_render",
                "device-lost listeners took {took:?} (budget {DEVICE_LOST_LISTENER_BUDGET:?})"
            );
        }
    }

    /// Calls each listener that is still registered, in order. No lock is held during a call.
    fn call_all(&self, info: &DeviceLostInfo) {
        for &id in &self.ids {
            let Some(listener) = self.registry.get(id) else {
                continue;
            };
            let outer = CATCHING.replace(true);
            let result = catch_unwind(AssertUnwindSafe(|| listener(info)));
            CATCHING.set(outer);
            if let Err(payload) = result {
                tracing::error!(
                    target: "regia_render",
                    "a device-lost listener panicked: {}; the next one runs",
                    crate::device_restart::panic_message(payload.as_ref())
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Log = Arc<Mutex<Vec<&'static str>>>;

    /// A registry of the test's own: the process-wide one is shared with the other tests.
    fn registry() -> &'static Registry {
        Box::leak(Box::new(Registry::new()))
    }

    fn info() -> DeviceLostInfo {
        DeviceLostInfo {
            reason: "unknown",
            message: "test".to_owned(),
        }
    }

    fn lose(registry: &'static Registry) {
        if let Some(batch) = registry.begin() {
            batch.call_all(&info());
        }
    }

    fn logs(log: &Log, name: &'static str) -> Listener {
        let log = log.clone();
        Arc::new(move |_| log.lock().expect("log").push(name))
    }

    fn taken(log: &Log) -> Vec<&'static str> {
        std::mem::take(&mut *log.lock().expect("log"))
    }

    #[test]
    fn listeners_run_in_registration_order_on_every_loss() {
        let (registry, log) = (registry(), Log::default());
        let _a = registry.add(logs(&log, "a"));
        let _b = registry.add(logs(&log, "b"));
        let _c = registry.add(logs(&log, "c"));
        lose(registry);
        assert_eq!(taken(&log), ["a", "b", "c"]);
        lose(registry);
        assert_eq!(taken(&log), ["a", "b", "c"], "a second loss, after a recovery");
    }

    #[test]
    fn removed_and_dropped_handles_do_not_run() {
        let (registry, log) = (registry(), Log::default());
        let a = registry.add(logs(&log, "a"));
        let b = registry.add(logs(&log, "b"));
        let _c = registry.add(logs(&log, "c"));
        a.remove();
        drop(b);
        lose(registry);
        assert_eq!(taken(&log), ["c"]);
        assert_eq!(registry.entries().len(), 1);
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn a_panicking_listener_does_not_stop_the_next() {
        let (registry, log) = (registry(), Log::default());
        let _a = registry.add(Arc::new(|_| panic!("test: this listener panics")));
        let _b = registry.add(logs(&log, "b"));
        lose(registry);
        assert_eq!(taken(&log), ["b"]);
        assert!(!catching_listener_panic(), "a later panic is an ordinary one");
    }

    /// A listener may register and unregister; what it adds waits for the next loss.
    #[test]
    fn a_listener_may_change_the_registrations() {
        let (registry, log) = (registry(), Log::default());
        let later: Arc<Mutex<Option<ListenerHandle>>> = Arc::default();
        let added: Arc<Mutex<Option<ListenerHandle>>> = Arc::default();
        let _first = registry.add(Arc::new({
            let (later, added, log) = (later.clone(), added.clone(), log.clone());
            move |_| {
                drop(later.lock().expect("later").take());
                let mut added = added.lock().expect("added");
                added.get_or_insert_with(|| registry.add(logs(&log, "added")));
            }
        }));
        *later.lock().expect("later") = Some(registry.add(logs(&log, "later")));
        lose(registry);
        assert!(taken(&log).is_empty(), "one was removed, the other came too late");
        lose(registry);
        assert_eq!(taken(&log), ["added"]);
    }

    #[test]
    fn a_batch_counts_as_running_until_it_is_dropped() {
        let registry = registry();
        assert!(
            registry.begin().is_none(),
            "nothing to wait for without listeners"
        );
        let seen = Arc::new(AtomicUsize::new(0));
        let _handle = registry.add(Arc::new({
            let seen = seen.clone();
            move |_| seen.store(registry.running.load(Ordering::Acquire), Ordering::Release)
        }));
        let batch = registry.begin().expect("one listener");
        batch.call_all(&info());
        assert_eq!(seen.load(Ordering::Acquire), 1, "during the call");
        assert_eq!(registry.running.load(Ordering::Acquire), 1);
        drop(batch);
        assert_eq!(registry.running.load(Ordering::Acquire), 0);
    }

    /// The signature gives a listener the loss and nothing of the ECS; `Fn + Send + Sync` is all
    /// it asks for.
    #[test]
    fn a_listener_gets_only_the_loss() {
        fn register<F: Fn(&DeviceLostInfo) + Send + Sync + 'static>() -> fn(F) -> ListenerHandle {
            on_device_lost
        }
        fn shareable<T: Send + Sync + 'static>() {}
        let _ = register::<fn(&DeviceLostInfo)>();
        shareable::<ListenerHandle>();
        // Every field, so that a new one has to be looked at here.
        let DeviceLostInfo {
            reason: _,
            message: _,
        } = info();
    }
}
