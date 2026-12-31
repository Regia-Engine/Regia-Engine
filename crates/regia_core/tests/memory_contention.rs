// SPDX-License-Identifier: MPL-2.0
//! The heap ledger under many allocating threads (ADR-16223): blocks freed on another thread than
//! the one that allocated them leave every count exact, so do more threads than the ledger has
//! thread blocks, a peak reached on several threads is reported within the slack of ADR-16269 (and
//! to the byte under `exact_peaks`), and a hand-run timing of small blocks allocated and freed on
//! every core at once.
//!
//! Each test uses a subsystem no other test in this binary touches.

use std::hint::black_box;
use std::sync::mpsc;
use std::time::Instant;

use regia_core::memory::{self, Subsystem, TaggingAllocator};

#[global_allocator]
static ALLOC: TaggingAllocator = TaggingAllocator::system();

/// A block on its way to the thread that frees it.
struct Block(Box<[u8; 48]>);

#[test]
fn blocks_freed_on_other_threads_leave_the_counts_exact() {
    const THREADS: usize = 8;
    const BLOCKS: usize = 2_000;
    let before = memory::snapshot().subsystem(Subsystem::Audio);
    let (sender, receiver) = mpsc::channel::<Block>();
    let makers: Vec<_> = (0..THREADS)
        .map(|_| {
            let sender = sender.clone();
            std::thread::spawn(move || {
                for i in 0..BLOCKS {
                    // Only the block is made in the scope: the channel's own nodes stay unscoped.
                    let block = memory::scoped(Subsystem::Audio, || Box::new([i as u8; 48]));
                    if sender.send(Block(block)).is_err() {
                        return;
                    }
                }
            })
        })
        .collect();
    drop(sender);
    let freer = std::thread::spawn(move || {
        let mut freed = 0;
        for Block(block) in receiver {
            drop(black_box(block));
            freed += 1;
        }
        freed
    });
    for maker in makers {
        maker.join().expect("a maker thread ends");
    }
    let freed = freer.join().expect("the freeing thread ends");
    assert_eq!(freed, THREADS * BLOCKS);
    assert!(
        memory::counting_enabled(),
        "the tagging allocator counts by default"
    );
    let after = memory::snapshot().subsystem(Subsystem::Audio);
    assert_eq!(
        after.live_allocations, before.live_allocations,
        "every block was freed"
    );
    assert_eq!(after.live_bytes, before.live_bytes, "every byte was freed");
    assert_eq!(
        after.total_allocations - before.total_allocations,
        (THREADS * BLOCKS) as u64,
        "every block was counted once"
    );
    assert_eq!(
        after.total_bytes - before.total_bytes,
        (THREADS * BLOCKS * 48) as u64
    );
    assert!(after.peak_bytes >= 48, "a live block set the peak");
}

/// Runs `threads` threads that each make `blocks` boxes of `SIZE` bytes in `subsystem`, waits until
/// every thread holds all of its boxes, calls `held` on the waiting main thread, then lets the
/// threads free their boxes and end.
fn hold_on_many_threads<const SIZE: usize>(
    threads: usize,
    blocks: usize,
    subsystem: Subsystem,
    held: impl FnOnce(),
) {
    let all_held = std::sync::Arc::new(std::sync::Barrier::new(threads + 1));
    let release = std::sync::Arc::new(std::sync::Barrier::new(threads + 1));
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            let (all_held, release) = (all_held.clone(), release.clone());
            std::thread::spawn(move || {
                let mut boxes = Vec::with_capacity(blocks);
                {
                    let _scope = memory::enter(subsystem);
                    for i in 0..blocks {
                        boxes.push(Box::new([i as u8; SIZE]));
                    }
                }
                all_held.wait();
                release.wait();
                drop(black_box(boxes));
            })
        })
        .collect();
    all_held.wait();
    held();
    release.wait();
    for worker in workers {
        worker.join().expect("a worker ends");
    }
}

#[test]
fn more_threads_than_owned_blocks_leave_the_counts_exact() {
    // Past 128 counting threads, later threads share blocks and write them with read-modify-writes.
    const THREADS: usize = 200;
    const BLOCKS: usize = 50;
    const SIZE: usize = 32;
    let before = memory::snapshot().subsystem(Subsystem::Scene);
    hold_on_many_threads::<SIZE>(THREADS, BLOCKS, Subsystem::Scene, || {
        let held = memory::snapshot().subsystem(Subsystem::Scene);
        assert_eq!(
            held.live_allocations - before.live_allocations,
            (THREADS * BLOCKS) as u64,
            "every held block is live"
        );
        assert_eq!(
            held.live_bytes - before.live_bytes,
            (THREADS * BLOCKS * SIZE) as u64
        );
        assert!(held.peak_bytes >= held.live_bytes, "the peak is never below live");
    });
    let after = memory::snapshot().subsystem(Subsystem::Scene);
    assert_eq!(
        after.live_allocations, before.live_allocations,
        "every block was freed"
    );
    assert_eq!(after.live_bytes, before.live_bytes, "every byte was freed");
    assert_eq!(
        after.total_allocations - before.total_allocations,
        (THREADS * BLOCKS) as u64,
        "every block was counted once"
    );
    assert_eq!(
        after.total_bytes - before.total_bytes,
        (THREADS * BLOCKS * SIZE) as u64
    );
}

#[test]
fn a_peak_reached_on_several_threads_is_reported_within_the_slack() {
    // Blocks below the publish threshold, so each thread's bytes wait in its own block until
    // they add up to it.
    const THREADS: usize = 4;
    const BLOCKS: usize = 64;
    const SIZE: usize = 16 * 1024;
    let before = memory::snapshot().subsystem(Subsystem::Navigation);
    let true_peak = before.live_bytes + (THREADS * BLOCKS * SIZE) as u64;
    hold_on_many_threads::<SIZE>(THREADS, BLOCKS, Subsystem::Navigation, || {
        let held = memory::snapshot().subsystem(Subsystem::Navigation);
        assert_eq!(held.live_bytes, true_peak, "live bytes are exact");
        assert!(held.peak_bytes >= held.live_bytes);
    });
    let after = memory::snapshot().subsystem(Subsystem::Navigation);
    assert_eq!(after.live_bytes, before.live_bytes, "every byte was freed");
    let slack = memory::peak_slack_bytes();
    assert!(
        after.peak_bytes + slack >= true_peak,
        "peak {} is within {slack} of the true peak {true_peak}",
        after.peak_bytes
    );
    // Only the threads that changed a row hold its unpublished bytes, under one threshold each.
    assert!(
        after.peak_bytes + THREADS as u64 * memory::PEAK_PUBLISH_THRESHOLD >= true_peak,
        "peak {} is within one threshold per allocating thread of {true_peak}",
        after.peak_bytes
    );
    assert!(after.peak_bytes <= true_peak, "no peak above the true one");
}

#[test]
fn exact_peaks_hold_a_peak_reached_on_several_threads_to_the_byte() {
    const THREADS: usize = 4;
    const BLOCKS: usize = 64;
    const SIZE: usize = 1024;
    let _exact = memory::exact_peaks();
    let before = memory::snapshot().subsystem(Subsystem::Vfx);
    let true_peak = before.live_bytes + (THREADS * BLOCKS * SIZE) as u64;
    hold_on_many_threads::<SIZE>(THREADS, BLOCKS, Subsystem::Vfx, || {});
    let after = memory::snapshot().subsystem(Subsystem::Vfx);
    assert_eq!(after.live_bytes, before.live_bytes, "every byte was freed");
    assert_eq!(
        after.peak_bytes, true_peak,
        "with exact peaks the peak is the true one"
    );
}

/// Hand-run timing (`cargo test --release -p regia_core --test memory_contention -- --ignored
/// --nocapture`; `REGIA_ALLOC_BENCH_THREADS` sets the thread count, default every core): each thread
/// allocates and frees 64-byte blocks in the same subsystem, so every thread changes the same
/// ledger row.
/// `REGIA_ALLOC_BENCH_COUNTING=0` runs the same loop with the ledger switched off, which leaves the
/// header write and the system allocator: the difference between the two runs is the ledger's cost.
/// `REGIA_ALLOC_BENCH_ROUNDS` sets the rounds per thread (default 400 000); longer runs put the
/// thread start-up and the scheduler's noise below the per-pair cost.
#[test]
#[ignore = "hand-run timing"]
fn small_blocks_on_every_core_at_once() {
    let rounds = std::env::var("REGIA_ALLOC_BENCH_ROUNDS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(400_000)
        .max(1);
    let threads = std::env::var("REGIA_ALLOC_BENCH_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .or_else(|| std::thread::available_parallelism().ok().map(usize::from))
        .unwrap_or(4)
        .max(1);
    let counting = std::env::var("REGIA_ALLOC_BENCH_COUNTING").as_deref() != Ok("0");
    if counting {
        memory::enable_counting();
    } else {
        memory::disable_counting();
    }
    let start = Instant::now();
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                let _scope = memory::enter(Subsystem::Ui);
                for i in 0..rounds {
                    black_box(Box::new([i as u8; 64]));
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("a worker ends");
    }
    let elapsed = start.elapsed();
    memory::enable_counting();
    let ops = (threads * rounds) as f64;
    println!(
        "{threads} threads x {rounds} alloc+free, counting {}: {:.1} ms, {:.1} ns per alloc+free per thread, {:.2} M pairs/s",
        if counting { "on" } else { "off" },
        elapsed.as_secs_f64() * 1e3,
        elapsed.as_secs_f64() * 1e9 * threads as f64 / ops,
        ops / elapsed.as_secs_f64() / 1e6
    );
}
