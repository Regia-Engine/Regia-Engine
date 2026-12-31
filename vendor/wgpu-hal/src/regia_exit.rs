//! Regia patch (ADR-16433): time HAL destroys by shutdown stage, and optionally leak them.
//!
//! wgpu drops a buffer or texture by calling the device's destroy immediately, and drops a queue
//! by waiting for it to go idle with no timeout. On a large scene that is thousands of driver
//! calls on the thread that also owns the window. When [`set_skip_gpu_teardown`] is set, those
//! calls forget the native object instead. The caller then forgets the device, including its
//! memory allocator, so the allocator's drop does not free blocks that still back the leaked
//! objects. The process exit closes the device and the kernel reclaims the allocations
//! (ADR-16433). Forgetting is a leak, not undefined behavior in Rust; destroying the device
//! while those objects are still live would be.

use core::sync::atomic::{AtomicBool, Ordering};

/// Shutdown stages the engine's exit log names. The index is the slot in [`StageReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Swapchain unconfigure and discarded surface textures.
    Surface = 0,
    /// Pipelines, layouts, bind groups and shader modules.
    Pipelines = 1,
    /// Buffers, textures, views, samplers and similar allocations.
    BuffersTextures = 2,
    /// Queue idle waits and fences.
    DeviceQueue = 3,
}

const STAGES: usize = 4;

impl Stage {
    fn index(self) -> usize {
        self as usize
    }

    /// Log name, matching the engine's `gpu_shutdown` span.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Surface => "surface",
            Stage::Pipelines => "pipelines",
            Stage::BuffersTextures => "buffers/textures",
            Stage::DeviceQueue => "device/queue",
        }
    }
}

/// When set, [`release`] and [`release_wait`] do not call the driver.
static SKIP: AtomicBool = AtomicBool::new(false);

/// `true`: destroy and idle-wait leak the native object instead of calling the driver.
pub fn set_skip_gpu_teardown(skip: bool) {
    SKIP.store(skip, Ordering::Release);
}

/// Whether GPU destroys are currently leaked. See [`set_skip_gpu_teardown`].
pub fn skip_gpu_teardown() -> bool {
    SKIP.load(Ordering::Acquire)
}

/// Driver time accumulated since the last [`reset_stage_counters`] or [`take_stage_report`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageReport {
    /// Nanoseconds spent inside the driver, per [`Stage`] index.
    pub nanos: [u64; STAGES],
    /// Destroys and waits that called the driver.
    pub calls: [u64; STAGES],
    /// Destroys and waits that were leaked because the skip flag was set.
    pub skipped: [u64; STAGES],
}

impl StageReport {
    /// One log line: `surface 0.0 ms (0 calls, 0 skipped), ...`.
    pub fn line(&self) -> alloc::string::String {
        let mut out = alloc::string::String::new();
        for (index, stage) in [
            Stage::Surface,
            Stage::Pipelines,
            Stage::BuffersTextures,
            Stage::DeviceQueue,
        ]
        .into_iter()
        .enumerate()
        {
            if index > 0 {
                out.push_str(", ");
            }
            let ms = self.nanos[stage.index()] as f64 / 1e6;
            out.push_str(&alloc::format!(
                "{} {ms:.1} ms ({} calls, {} skipped)",
                stage.name(),
                self.calls[stage.index()],
                self.skipped[stage.index()]
            ));
        }
        out
    }
}

#[cfg(any(dx12, gles_with_std, metal, vulkan))]
mod tally {
    use super::STAGES;
    use std::sync::Mutex;
    #[cfg(not(target_arch = "wasm32"))]
    use std::time::Instant;

    /// `std::time::Instant::now` traps in a browser, so a browser build counts the calls and leaves
    /// the nanosecond slots at zero.
    #[cfg(target_arch = "wasm32")]
    #[derive(Clone, Copy)]
    pub struct Instant;

    #[cfg(target_arch = "wasm32")]
    impl Instant {
        fn now() -> Self {
            Self
        }

        fn elapsed(self) -> core::time::Duration {
            core::time::Duration::ZERO
        }
    }

    pub struct Totals {
        pub nanos: [u64; STAGES],
        pub calls: [u64; STAGES],
        pub skipped: [u64; STAGES],
    }

    pub static TOTALS: Mutex<Totals> = Mutex::new(Totals {
        nanos: [0; STAGES],
        calls: [0; STAGES],
        skipped: [0; STAGES],
    });

    pub fn begin() -> Instant {
        Instant::now()
    }

    pub fn add_destroy(stage: usize, started: Instant) {
        let mut totals = TOTALS.lock().unwrap_or_else(|err| err.into_inner());
        let nanos = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        totals.nanos[stage] = totals.nanos[stage].saturating_add(nanos);
        totals.calls[stage] = totals.calls[stage].saturating_add(1);
    }

    pub fn add_skip(stage: usize) {
        let mut totals = TOTALS.lock().unwrap_or_else(|err| err.into_inner());
        totals.skipped[stage] = totals.skipped[stage].saturating_add(1);
    }

    pub fn reset() {
        let mut totals = TOTALS.lock().unwrap_or_else(|err| err.into_inner());
        *totals = Totals {
            nanos: [0; STAGES],
            calls: [0; STAGES],
            skipped: [0; STAGES],
        };
    }

    pub fn take() -> super::StageReport {
        let mut totals = TOTALS.lock().unwrap_or_else(|err| err.into_inner());
        let report = super::StageReport {
            nanos: totals.nanos,
            calls: totals.calls,
            skipped: totals.skipped,
        };
        *totals = Totals {
            nanos: [0; STAGES],
            calls: [0; STAGES],
            skipped: [0; STAGES],
        };
        report
    }
}

#[cfg(not(any(dx12, gles_with_std, metal, vulkan)))]
mod tally {
    use super::STAGES;
    use core::sync::atomic::{AtomicUsize, Ordering};

    /// Call and skip counts. A build with no GPU backend has no `std::time`, so the
    /// nanosecond slots stay zero; the counts still have to move or a skip looks like a no-op.
    static CALLS: [AtomicUsize; STAGES] = [
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ];
    static SKIPPED: [AtomicUsize; STAGES] = [
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ];

    #[derive(Clone, Copy)]
    pub struct Instant;

    pub fn begin() -> Instant {
        Instant
    }

    pub fn add_destroy(stage: usize, _started: Instant) {
        CALLS[stage].fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_skip(stage: usize) {
        SKIPPED[stage].fetch_add(1, Ordering::Relaxed);
    }

    fn take_slot(slot: &[AtomicUsize; STAGES]) -> [u64; STAGES] {
        let mut out = [0; STAGES];
        for (index, cell) in slot.iter().enumerate() {
            out[index] = u64::try_from(cell.swap(0, Ordering::Relaxed)).unwrap_or(u64::MAX);
        }
        out
    }

    pub fn reset() {
        let _ = take_slot(&CALLS);
        let _ = take_slot(&SKIPPED);
    }

    pub fn take() -> super::StageReport {
        super::StageReport {
            nanos: [0; STAGES],
            calls: take_slot(&CALLS),
            skipped: take_slot(&SKIPPED),
        }
    }
}

/// Zeroes the per-stage counters. The clean exit does this before the GPU teardown.
pub fn reset_stage_counters() {
    tally::reset();
}

/// Returns the counters and zeroes them.
pub fn take_stage_report() -> StageReport {
    tally::take()
}

/// Destroys `value`, or forgets it when [`skip_gpu_teardown`] is set. `destroy` runs only when
/// the flag is clear; it is the backend's real destroy.
pub fn release<T>(stage: Stage, value: T, destroy: impl FnOnce(T)) {
    if skip_gpu_teardown() {
        tally::add_skip(stage.index());
        core::mem::forget(value);
        return;
    }
    let started = tally::begin();
    destroy(value);
    tally::add_destroy(stage.index(), started);
}

/// Runs `wait` (a queue idle wait), or returns `Ok(())` without calling it when
/// [`skip_gpu_teardown`] is set. An unbounded idle wait is what makes a queue drop stall.
pub fn release_wait(stage: Stage, wait: impl FnOnce() -> Result<(), crate::DeviceError>) -> Result<(), crate::DeviceError> {
    if skip_gpu_teardown() {
        tally::add_skip(stage.index());
        return Ok(());
    }
    let started = tally::begin();
    let result = wait();
    tally::add_destroy(stage.index(), started);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use core::sync::atomic::AtomicBool;

    /// One test at a time. The skip flag is process-wide, and these tests flip it.
    static GATE: AtomicBool = AtomicBool::new(false);

    struct Gate;

    impl Gate {
        fn enter() -> Self {
            while GATE
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                core::hint::spin_loop();
            }
            set_skip_gpu_teardown(false);
            reset_stage_counters();
            Self
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            set_skip_gpu_teardown(false);
            let _ = take_stage_report();
            GATE.store(false, Ordering::Release);
        }
    }

    struct Probe(Arc<AtomicBool>);

    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn skip_forgets_the_object_and_a_later_destroy_runs_drop() {
        let _gate = Gate::enter();
        set_skip_gpu_teardown(true);
        let flag = Arc::new(AtomicBool::new(false));
        release(Stage::BuffersTextures, Probe(flag.clone()), drop);
        assert!(
            !flag.load(Ordering::SeqCst),
            "the skip path must not run the destructor"
        );
        let skipped = take_stage_report();
        assert_eq!(skipped.skipped[Stage::BuffersTextures.index()], 1);
        assert_eq!(skipped.calls[Stage::BuffersTextures.index()], 0);

        set_skip_gpu_teardown(false);
        release(Stage::BuffersTextures, Probe(flag.clone()), drop);
        assert!(flag.load(Ordering::SeqCst), "the destroy path drops");
        let called = take_stage_report();
        assert_eq!(called.calls[Stage::BuffersTextures.index()], 1);
        assert_eq!(called.skipped[Stage::BuffersTextures.index()], 0);
    }

    #[test]
    fn skip_does_not_call_the_idle_wait() {
        let _gate = Gate::enter();
        set_skip_gpu_teardown(true);
        let mut ran = false;
        let result = release_wait(Stage::DeviceQueue, || {
            ran = true;
            Ok(())
        });
        assert!(result.is_ok());
        assert!(!ran);
        set_skip_gpu_teardown(false);
        let result = release_wait(Stage::DeviceQueue, || {
            ran = true;
            Ok(())
        });
        assert!(result.is_ok());
        assert!(ran);
        let _ = take_stage_report();
    }
}
