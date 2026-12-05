// SPDX-License-Identifier: MPL-2.0
//! Observational pacing timeout micro (ADR-10796). Compare --pacer with no flag,
//! interleaving five runs of each on the same host. No timing assertion.
use regia_platform::frame_pacing::{DisplayPacer, PacingSource, VsyncTicks};
use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

fn clock() -> u64 {
    0
}
fn main() {
    let paced = std::env::args().any(|a| a == "--pacer");
    let _pacer =
        paced.then(|| DisplayPacer::new(Arc::new(VsyncTicks::default()), PacingSource::default(), clock));
    for condvar in [false, true] {
        let wait = Duration::from_micros(8_333);
        let mutex = Mutex::new(());
        let cv = Condvar::new();
        let mut late = Vec::with_capacity(1000);
        for _ in 0..1000 {
            let start = Instant::now();
            if condvar {
                let guard = mutex.lock().unwrap_or_else(|p| p.into_inner());
                drop(cv.wait_timeout(guard, wait).unwrap_or_else(|p| p.into_inner()));
            } else {
                std::thread::sleep(wait);
            }
            late.push(start.elapsed().saturating_sub(wait).as_nanos());
        }
        late.sort_unstable();
        println!(
            "paced={paced} condvar={condvar} n=1000 late_p50_ns={} late_p99_ns={}",
            late[500], late[990]
        );
    }
    // Desktop runs this software cap, because it has no display tick source.
    let mut cap = regia_app::FramePacing::new(Some(120.0));
    let period = Duration::from_secs_f64(1.0 / 120.0);
    for _ in 0..10 {
        let _ = cap.wait();
    }
    let mut intervals = Vec::with_capacity(1000);
    let mut jitter = Vec::with_capacity(1000);
    let mut last = Instant::now();
    for _ in 0..1000 {
        let _ = cap.wait();
        let now = Instant::now();
        let interval = now.saturating_duration_since(last).as_nanos();
        intervals.push(interval);
        jitter.push(interval.abs_diff(period.as_nanos()));
        last = now;
    }
    intervals.sort_unstable();
    jitter.sort_unstable();
    println!(
        "paced={paced} software_cap=true n=1000 interval_p50_ns={} interval_p99_ns={} jitter_p99_ns={}",
        intervals[500], intervals[990], jitter[990]
    );
}
