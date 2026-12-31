// SPDX-License-Identifier: MPL-2.0
//! Graph swaps inside the real-time callback allocate nothing after warm-up.
//!
//! Its own test binary: the counter is per thread, so the harness's threads do not count.
//! The counting allocator is `unsafe` (the same pattern as the VFX entry-alloc test).

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use kira::Frame;
use regia_audio::{CallbackScope, GraphSwap, LastBlock, note_alloc, rt_stats};

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn allocations() -> u64 {
    ALLOCATIONS.try_with(Cell::get).unwrap_or(0)
}

// SAFETY: forwards to the system allocator unchanged; only counts calls.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_alloc();
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's contract is passed through.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is passed through.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_alloc();
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's contract is passed through.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[derive(Debug)]
struct Graph {
    gain: f32,
    curve: Vec<f32>,
}

fn render(graph: &Graph, out: &mut [Frame]) {
    let gain = graph.gain;
    for frame in out.iter_mut() {
        *frame = Frame {
            left: gain,
            right: gain,
        };
    }
    let _ = graph.curve.first();
}

#[test]
fn graph_swaps_allocate_nothing_inside_the_callback() {
    let swap = GraphSwap::new(Graph {
        gain: 0.8,
        curve: vec![0.8; 64],
    });
    {
        let _scope = CallbackScope::enter();
        let loaded = swap.load().expect("warm load");
        let mut out = [Frame::ZERO; 32];
        render(&loaded, &mut out);
        swap.release(loaded).expect("warm release");
    }
    swap.reclaim();
    let _warm = vec![0u8; 8];
    drop(_warm);

    for step in 0..8 {
        swap.publish(Graph {
            gain: 0.1 * step as f32,
            curve: vec![step as f32; 64],
        });
        swap.reclaim();
        let before = allocations();
        let before_stats = rt_stats().callback_allocs;
        {
            let _scope = CallbackScope::enter();
            match swap.load() {
                Some(loaded) => {
                    let mut out = [Frame::ZERO; 32];
                    render(&loaded, &mut out);
                    match swap.release(loaded) {
                        Ok(()) => {}
                        Err(held) => {
                            // The retire queue is full. Keep the clone until the game thread
                            // can take it; do not drop it in this scope.
                            let _kept: Arc<Graph> = held;
                            std::mem::forget(_kept);
                        }
                    }
                }
                None => {
                    let mut out = [Frame::ZERO; 32];
                    let mut last = LastBlock::from_samples(0.8, 0.8);
                    last.fade_into(&mut out);
                }
            }
        }
        assert_eq!(allocations(), before, "callback allocated on swap {step}");
        assert_eq!(
            rt_stats().callback_allocs,
            before_stats,
            "callback alloc counter moved on swap {step}"
        );
    }
    swap.reclaim();
}

#[test]
fn a_held_graph_lock_fades_without_allocating() {
    let swap = GraphSwap::new(Graph {
        gain: 0.8,
        curve: vec![0.8; 32],
    });
    let _warm = CallbackScope::enter();
    drop(_warm);
    let guard = swap.write_lock();
    let before = allocations();
    let before_stats = rt_stats();
    {
        let _scope = CallbackScope::enter();
        assert!(swap.load().is_none());
        let mut out = [Frame {
            left: 0.8,
            right: 0.8,
        }; 32];
        let mut last = LastBlock::from_samples(0.8, 0.8);
        last.fade_into(&mut out);
        let end = out[out.len() - 1];
        assert!(end.left.abs() < 0.05 && end.right.abs() < 0.05);
        assert!(out[0].left > 0.4);
    }
    assert_eq!(allocations(), before);
    let after = rt_stats();
    assert!(after.misses > before_stats.misses);
    assert!(after.fades > before_stats.fades);
    drop(guard);
}
