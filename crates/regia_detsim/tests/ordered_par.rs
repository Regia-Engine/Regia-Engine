// SPDX-License-Identifier: MPL-2.0
//! The ordered parallel map and fold (ADR-16119): the same bits for every worker count, the
//! FTZ/DAZ guard at every chunk, and the fold's chunk-size dependence.

use regia_detsim::fpu::{self, FpCheckPoint};
use regia_detsim::math;
use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar, TaskPool, ordered_par_fold, ordered_par_map};

/// Worker counts of the bit-identity matrix.
const POOL_SIZES: [usize; 5] = [1, 2, 4, 8, 16];

/// Chunk size of the bit-identity matrix: not a power of two, so the last chunk is short.
const CHUNK: usize = 250;

fn chunk(n: usize) -> ChunkSize {
    ChunkSize::new(n).expect("non-zero chunk")
}

fn pool(threads: usize) -> TaskPool {
    bevy_tasks::TaskPoolBuilder::new().num_threads(threads).build()
}

/// Inputs spread over several binades, including values whose kernel output passes through the
/// subnormal range.
fn inputs(len: usize) -> Vec<f32> {
    (0..len)
        .map(|i| {
            let k = (i as u32).wrapping_mul(2_654_435_761) >> 8;
            (k as f32) * (1.0 / 16_777_216.0) * 8.0 - 4.0
        })
        .collect()
}

/// A float-heavy pure kernel of `(index, item)`: libm transcendentals, a division, and a product
/// that is subnormal under the IEEE default and flushed to zero under FTZ, scaled back into the
/// normal range so the difference reaches the output bits.
fn kernel(i: usize, x: &f32) -> f32 {
    let t = math::sin(*x * 0.37 + (i % 1024) as f32 * 1.0e-3);
    let c = math::cos(*x * 1.3);
    let tiny = f32::MIN_POSITIVE * (0.25 + 0.5 * t * t);
    let sub = tiny * (0.5 + 0.25 * c);
    let scaled = sub * 1.0e30;
    let smooth = math::sqrt(*x * *x + 1.0) / (1.5 + c);
    scaled + smooth * t + math::exp(-(*x * *x)) * 0.125
}

fn add(a: f32, b: f32) -> f32 {
    a + b
}

fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|v| v.to_bits()).collect()
}

/// FNV-1a over the output bits.
fn hash(values: &[f32]) -> u64 {
    values.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, v| {
        v.to_bits()
            .to_le_bytes()
            .iter()
            .fold(h, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
    })
}

/// The serial reference: a plain loop in index order.
fn serial_map(items: &[f32]) -> Vec<f32> {
    items.iter().enumerate().map(|(i, x)| kernel(i, x)).collect()
}

#[test]
fn kernel_produces_subnormals() {
    fpu::ensure_default_fp_env();
    let subnormals = inputs(10_000)
        .iter()
        .enumerate()
        .filter(|(i, x)| {
            let t = math::sin(**x * 0.37 + (*i % 1024) as f32 * 1.0e-3);
            let c = math::cos(**x * 1.3);
            (f32::MIN_POSITIVE * (0.25 + 0.5 * t * t) * (0.5 + 0.25 * c)).is_subnormal()
        })
        .count();
    assert!(subnormals > 9_000, "{subnormals} subnormal products");
}

#[test]
fn map_and_fold_bits_match_for_every_worker_count() {
    fpu::ensure_default_fp_env();
    for len in [10_000, 100_000] {
        let items = inputs(len);
        let reference = serial_map(&items);
        let serial = OrderedPar::new(chunk(CHUNK)).with_workers(ChunkWorkers::Serial);
        let reference_fold = serial.fold(&items, kernel, add, 0.0).output;
        let map = serial.map(&items, kernel).output;
        assert_eq!(bits(&map), bits(&reference), "serial map, {len} items");
        for threads in POOL_SIZES {
            let pool = pool(threads);
            let exec = serial.with_workers(ChunkWorkers::Pool(&pool));
            let run = exec.map(&items, kernel);
            assert_eq!(
                hash(&run.output),
                hash(&reference),
                "{len} items, {threads} workers"
            );
            assert_eq!(
                bits(&run.output),
                bits(&reference),
                "{len} items, {threads} workers"
            );
            assert_eq!(run.fp.chunks(), chunk(CHUNK).chunk_count(len) as u64);
            assert_eq!(run.fp.corrections(), 0, "{:?}", run.fp);
            let fold = exec.fold(&items, kernel, add, 0.0).output;
            assert_eq!(
                fold.to_bits(),
                reference_fold.to_bits(),
                "fold, {len} items, {threads} workers"
            );
        }
    }
}

#[test]
fn the_compute_pool_gives_the_same_bits() {
    fpu::ensure_default_fp_env();
    let items = inputs(10_000);
    let reference = serial_map(&items);
    let _ = bevy_tasks::ComputeTaskPool::get_or_init(|| pool(4));
    let map = ordered_par_map(&items, chunk(CHUNK), kernel);
    assert_eq!(bits(&map), bits(&reference));
    let fold = ordered_par_fold(&items, chunk(CHUNK), kernel, add, 0.0);
    let serial_fold = OrderedPar::new(chunk(CHUNK))
        .with_workers(ChunkWorkers::Serial)
        .fold(&items, kernel, add, 0.0)
        .output;
    assert_eq!(fold.to_bits(), serial_fold.to_bits());
}

/// The fold's shape is fixed by the chunk size: one chunk and one-item chunks both reduce to the
/// plain left fold, while chunk size 2 groups the four values into pairs and rounds differently.
/// Float addition is not associative, so a sim must treat the chunk size as part of its definition.
#[test]
fn fold_bits_depend_on_chunk_size_not_on_workers() {
    fpu::ensure_default_fp_env();
    // In f32, 1e8 + 1 rounds back to 1e8.
    let items = [1.0e8_f32, 1.0, -1.0e8, 1.0];
    let left = items.iter().fold(0.0_f32, |a, b| a + b);
    assert_eq!(left, 1.0);
    let pool = pool(4);
    for n in [1, 2, 4, 5] {
        let serial = OrderedPar::new(chunk(n))
            .with_workers(ChunkWorkers::Serial)
            .fold(&items, |_, v| *v, add, 0.0)
            .output;
        let pooled = OrderedPar::new(chunk(n))
            .with_workers(ChunkWorkers::Pool(&pool))
            .fold(&items, |_, v| *v, add, 0.0)
            .output;
        assert_eq!(serial.to_bits(), pooled.to_bits(), "chunk {n}");
        // Pairs: (1e8 + 1) + (-1e8 + 1) = 1e8 + -1e8 = 0.
        let expected = if n == 2 { 0.0 } else { left };
        assert_eq!(serial, expected, "chunk {n}");
    }
}

#[test]
fn edge_chunk_sizes_and_empty_input() {
    fpu::ensure_default_fp_env();
    let pool = pool(4);
    let empty: [f32; 0] = [];
    let items = inputs(97);
    let reference = serial_map(&items);
    for n in [1, 96, 97, 98, 10_000] {
        let exec = OrderedPar::new(chunk(n)).with_workers(ChunkWorkers::Pool(&pool));
        assert_eq!(
            bits(&exec.map(&items, kernel).output),
            bits(&reference),
            "chunk {n}"
        );
        assert!(exec.map(&empty, kernel).output.is_empty());
        assert_eq!(exec.fold(&empty, kernel, add, 3.5).output, 3.5);
    }
}

/// A worker that inherited flush-to-zero (planted at thread spawn, as an audio or video library on
/// a shared pool could leave it) still runs every chunk under the IEEE default, the change is
/// reported once per chunk, and the worker gets its own setting back after each chunk.
#[test]
fn planted_ftz_on_workers_is_reset_for_every_chunk_and_restored() {
    fpu::ensure_default_fp_env();
    let supported = fpu::read_fp_env().supported;
    let items = inputs(10_000);
    let reference = serial_map(&items);
    let reference_fold = OrderedPar::new(chunk(CHUNK))
        .with_workers(ChunkWorkers::Serial)
        .fold(&items, kernel, add, 0.0)
        .output;
    let chunks = chunk(CHUNK).chunk_count(items.len()) as u64;

    let planted = bevy_tasks::TaskPoolBuilder::new()
        .num_threads(4)
        .on_thread_spawn(|| {
            fpu::set_flush_to_zero_for_tests();
        })
        .build();
    let exec = OrderedPar::new(chunk(CHUNK)).with_workers(ChunkWorkers::Pool(&planted));

    // The calling thread runs chunks too; plant it as well, so every chunk starts under FTZ.
    fpu::set_flush_to_zero_for_tests();
    let first = exec.map(&items, kernel);
    let second = exec.map(&items, kernel);
    let fold = exec.fold(&items, kernel, add, 0.0);
    let caller_after = fpu::read_fp_env();
    // The same kernel run directly under the planted FTZ, to show the planting changes the bits.
    let flushed = serial_map(&items[..CHUNK]);
    // Put the test thread back before any assertion can unwind with FTZ still set.
    fpu::ensure_default_fp_env();

    assert_eq!(bits(&first.output), bits(&reference));
    assert_eq!(bits(&second.output), bits(&reference));
    assert_eq!(fold.output.to_bits(), reference_fold.to_bits());
    assert_eq!(
        caller_after.flush_to_zero, supported,
        "the caller's own setting is restored: {caller_after:?}"
    );
    if supported {
        assert_ne!(
            bits(&flushed),
            bits(&reference[..CHUNK]),
            "FTZ changes this kernel's bits"
        );
        for run in [&first.fp, &second.fp] {
            assert_eq!(run.chunks(), chunks);
            assert_eq!(run.corrections(), chunks, "{run:?}");
            assert_eq!(run.during_chunk(), 0);
            let change = run.first_change().expect("a change is reported");
            assert_eq!(change.chunk, Some(0));
            assert_eq!(change.point, FpCheckPoint::BeforeStep);
            assert!(change.report.flush_to_zero, "{change:?}");
            assert_eq!(
                run.last_change().map(|c| c.chunk),
                Some(Some(chunks as usize - 1))
            );
        }
        // Every chunk plus the caller's combine pass started under FTZ.
        assert_eq!(fold.fp.corrections(), chunks + 1);
        assert_eq!(fold.fp.last_change().map(|c| c.chunk), Some(None));
    } else {
        assert_eq!(first.fp.corrections(), 0);
    }
}

/// A closure that sets flush-to-zero while its chunk runs is caught at chunk exit and counted as a
/// during-chunk change; the worker's setting is put back, so later chunks start at the default.
#[test]
fn ftz_set_inside_a_chunk_is_reported_as_during_chunk() {
    fpu::ensure_default_fp_env();
    let supported = fpu::read_fp_env().supported;
    let items = inputs(1_000);
    let pool = pool(4);
    let run = OrderedPar::new(chunk(100))
        .with_workers(ChunkWorkers::Pool(&pool))
        .map(&items, |i, x| {
            if i == 250 {
                fpu::set_flush_to_zero_for_tests();
            }
            kernel(i, x)
        });
    let caller_after = fpu::read_fp_env();
    fpu::ensure_default_fp_env();
    assert!(caller_after.was_default(), "{caller_after:?}");
    assert_eq!(run.output.len(), items.len());
    assert_eq!(run.fp.during_chunk(), u64::from(supported), "{:?}", run.fp);
    assert_eq!(run.fp.corrections(), u64::from(supported), "{:?}", run.fp);
    if supported {
        let change = run.fp.first_change().expect("found at chunk exit");
        assert_eq!(change.chunk, Some(2));
        assert_eq!(change.point, FpCheckPoint::AfterStep);
        assert_eq!(change.point.code(), "after_step");
    }
    // A second run starts every chunk at the default: the planted chunk's worker was restored.
    let again = OrderedPar::new(chunk(100))
        .with_workers(ChunkWorkers::Pool(&pool))
        .map(&items, kernel);
    assert_eq!(again.fp.corrections(), 0, "{:?}", again.fp);
    assert_eq!(bits(&again.output), bits(&serial_map(&items)));
}

/// The hash a cross-architecture run compares: print it with `--nocapture` on x86-64 and aarch64
/// (`ORDERED_PAR_HASH`), the two lines must match.
#[test]
fn cross_architecture_hash_line() {
    fpu::ensure_default_fp_env();
    let items = inputs(100_000);
    let pool = pool(8);
    let exec = OrderedPar::new(chunk(CHUNK)).with_workers(ChunkWorkers::Pool(&pool));
    let map = exec.map(&items, kernel).output;
    let fold = exec.fold(&items, kernel, add, 0.0).output;
    assert_eq!(bits(&map), bits(&serial_map(&items)));
    println!(
        "ORDERED_PAR_HASH map={:016x} fold={:08x}",
        hash(&map),
        fold.to_bits()
    );
}
