// SPDX-License-Identifier: MPL-2.0
//! Caller-owned ordered-map results keep their bits and storage across worker counts.

use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar};

#[test]
fn in_place_map_keeps_index_order_bits_and_scratch_capacity() {
    let input: Vec<_> = (0..203).map(|i| (i as f32 * 0.125, 0u32)).collect();
    let expected: Vec<_> = input
        .iter()
        .enumerate()
        .map(|(i, &(x, _))| (x, ((x * x + i as f32 * 0.001) / 3.0).to_bits()))
        .collect();
    for workers in [1, 2, 4, 8] {
        let pool = bevy_tasks::TaskPoolBuilder::new().num_threads(workers).build();
        let executor =
            OrderedPar::new(ChunkSize::new(8).expect("nonzero")).with_workers(ChunkWorkers::Pool(&pool));
        let mut output = input.clone();
        let mut scratch = Vec::new();
        for _ in 0..3 {
            let log = executor.map_in_place(&mut output, &mut scratch, |i, (x, bits)| {
                *bits = ((*x * *x + i as f32 * 0.001) / 3.0).to_bits();
            });
            assert_eq!(output, expected, "{workers} workers");
            assert_eq!(log.chunks(), 26);
            assert_eq!(log.corrections(), 0);
        }
        let ptr = output.as_ptr();
        let scratch_ptr = scratch.as_ptr();
        let _ = executor.map_in_place(&mut output, &mut scratch, |_, _| {});
        assert_eq!(ptr, output.as_ptr());
        assert_eq!(scratch_ptr, scratch.as_ptr());
    }
}

#[test]
fn empty_in_place_map_runs_no_closure() {
    let mut scratch = Vec::new();
    let log = OrderedPar::new(ChunkSize::new(8).expect("nonzero")).map_in_place(
        &mut [] as &mut [u32],
        &mut scratch,
        |_, _| panic!("empty"),
    );
    assert_eq!(log.chunks(), 0);
    assert!(scratch.is_empty());
}

#[test]
fn in_place_chunks_restore_inherited_ftz_and_merge_findings_in_index_order() {
    use regia_phys_core::fpu;
    fpu::ensure_default_fp_env();
    let supported = fpu::read_fp_env().supported;
    let kernel = |i: usize| std::hint::black_box(f32::MIN_POSITIVE) * (0.25 + i as f32 * 0.0001);
    let expected: Vec<_> = (0..203).map(|i| kernel(i).to_bits()).collect();
    let pool = bevy_tasks::TaskPoolBuilder::new()
        .num_threads(4)
        .on_thread_spawn(|| {
            fpu::set_flush_to_zero_for_tests();
        })
        .build();
    let exec = OrderedPar::new(ChunkSize::new(8).expect("nonzero")).with_workers(ChunkWorkers::Pool(&pool));
    let mut output = vec![0u32; expected.len()];
    let mut scratch = Vec::new();
    fpu::set_flush_to_zero_for_tests();
    let first = exec.map_in_place(&mut output, &mut scratch, |i, bits| *bits = kernel(i).to_bits());
    let second = exec.map_in_place(&mut output, &mut scratch, |i, bits| *bits = kernel(i).to_bits());
    let caller = fpu::read_fp_env();
    fpu::ensure_default_fp_env();
    assert_eq!(output, expected);
    assert_eq!(caller.flush_to_zero, supported);
    for log in [first, second] {
        assert_eq!(log.chunks(), 26);
        assert_eq!(log.corrections(), if supported { 26 } else { 0 });
        assert_eq!(log.during_chunk(), 0);
        if supported {
            assert_eq!(log.first_change().and_then(|change| change.chunk), Some(0));
            assert_eq!(log.last_change().and_then(|change| change.chunk), Some(25));
        }
    }
}

#[test]
fn in_place_guard_restores_the_callers_environment_on_unwind() {
    use regia_phys_core::fpu;
    fpu::ensure_default_fp_env();
    let before = fpu::read_fp_env();
    let mut output = [0u32; 8];
    let mut scratch = Vec::new();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        OrderedPar::new(ChunkSize::new(8).expect("nonzero"))
            .with_workers(ChunkWorkers::Serial)
            .map_in_place(&mut output, &mut scratch, |_, _| {
                fpu::set_flush_to_zero_for_tests();
                panic!("guard must unwind");
            });
    }));
    let after = fpu::read_fp_env();
    fpu::ensure_default_fp_env();
    assert!(panic.is_err());
    assert_eq!(after.was_default(), before.was_default());
}

#[test]
fn in_place_map_called_from_every_pool_thread_at_once_finishes_with_the_same_bits() {
    let input: Vec<_> = (0..203).map(|i| i as f32 * 0.375).collect();
    let expected: Vec<_> = input
        .iter()
        .enumerate()
        .map(|(i, &x)| (x * 0.5 + i as f32).to_bits() as f32)
        .collect();
    for workers in [2, 4, 8] {
        let pool = bevy_tasks::TaskPoolBuilder::new().num_threads(workers).build();
        let executor =
            OrderedPar::new(ChunkSize::new(8).expect("nonzero")).with_workers(ChunkWorkers::Pool(&pool));
        let executor = &executor;
        let input = &input;
        // As many callers as pool threads, each a pool task waiting on its own nested batch: every
        // thread is busy when the helpers are queued, so the callers' own claims must finish the work.
        let outputs = pool.scope(|scope| {
            for _ in 0..workers {
                scope.spawn(async move {
                    let mut output = input.clone();
                    let mut scratch = Vec::new();
                    let log = executor.map_in_place(&mut output, &mut scratch, |i, x| {
                        *x = (*x * 0.5 + i as f32).to_bits() as f32;
                    });
                    (output, log.chunks())
                });
            }
        });
        assert_eq!(outputs.len(), workers);
        for (output, chunks) in outputs {
            assert_eq!(output, expected, "{workers} workers");
            assert_eq!(chunks, 26);
        }
    }
}
