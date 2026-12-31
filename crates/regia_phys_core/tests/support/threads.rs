// SPDX-License-Identifier: MPL-2.0
//! A scoped-thread executor a test binary registers as the default for `World::step`, so `Fast`
//! steps with more than one worker run their stages on real threads under the `parallel` feature.

use regia_phys_core::TaskExecutor;

/// Runs worker `0` on the calling thread and workers `1..` on scoped OS threads.
pub struct ScopedThreads(pub usize);

impl TaskExecutor for ScopedThreads {
    fn max_concurrency(&self) -> usize {
        self.0
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = worker_count.clamp(1, self.0);
        if actual <= 1 {
            f(0);
            return;
        }
        std::thread::scope(|scope| {
            for worker in 1..actual {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

static THREADS: ScopedThreads = ScopedThreads(16);

/// Registers 16 scoped threads as this binary's default executor. Later calls keep the first
/// registration; without the `parallel` feature `World::step` never uses it.
pub fn register() {
    let _first = regia_phys_core::set_default_executor(&THREADS);
}
