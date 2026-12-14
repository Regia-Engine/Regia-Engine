// SPDX-License-Identifier: MPL-2.0
//! The allocation trace with the tagging allocator installed as the global allocator (ADR-13385):
//! blocks allocated after a mark and still live carry the allocating thread's call path, freed
//! ones (on any thread) leave the trace, and a disarmed trace records nothing.
//!
//! The trace is process-wide, so the tests in this binary run one at a time under `SERIAL`.

use std::sync::{Mutex, PoisonError};

use regia_core::memory::{
    self, AllocationTrace, CallFrame, MemoryOwner, Subsystem, TaggingAllocator, TraceConfig,
};

#[global_allocator]
static ALLOC: TaggingAllocator = TaggingAllocator::system();

static SERIAL: Mutex<()> = Mutex::new(());

static LOADER: MemoryOwner = MemoryOwner::new(Subsystem::Assets, "assets.trace_tracked_loader");
static DECODE: CallFrame = CallFrame::new("trace_tracked.decode");
static SCRATCH: CallFrame = CallFrame::new("trace_tracked.scratch");
static WORKER: CallFrame = CallFrame::new("trace_tracked.worker");

/// Records after `mark` whose path ends in `frame`.
fn after<'t>(
    trace: &'t AllocationTrace,
    mark: u64,
    frame: &'t str,
) -> impl Iterator<Item = &'t memory::TracedAllocation> {
    trace
        .records
        .iter()
        .filter(move |r| r.seq > mark && r.path.names().last() == Some(frame))
}

#[test]
fn live_blocks_after_a_mark_carry_their_call_path() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    memory::arm_trace(TraceConfig::default());
    let before = memory::trace_mark();
    let kept: Vec<u8> = {
        let _owner = memory::enter_owner(&LOADER);
        memory::scoped_frame(&DECODE, || Vec::with_capacity(5000))
    };
    memory::scoped_frame(&SCRATCH, || {
        let scratch: Vec<u8> = Vec::with_capacity(7000);
        drop(scratch);
    });
    let trace = memory::trace_snapshot();
    memory::disarm_trace();
    let rows: Vec<_> = after(&trace, before, "trace_tracked.decode").collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = rows[0];
    assert_eq!(row.bytes, 5000);
    assert_eq!(row.subsystem, Subsystem::Assets);
    assert_eq!(row.owner, Some("assets.trace_tracked_loader"));
    let path: Vec<&str> = row.path.names().collect();
    assert_eq!(path, ["assets.trace_tracked_loader", "trace_tracked.decode"]);
    assert_eq!(
        after(&trace, before, "trace_tracked.scratch").count(),
        0,
        "a block freed before the snapshot is not live"
    );
    drop(kept);
}

#[test]
fn a_block_freed_on_another_thread_leaves_the_trace() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    memory::arm_trace(TraceConfig::default());
    let before = memory::trace_mark();
    let block: Vec<u8> = std::thread::scope(|s| {
        s.spawn(|| memory::scoped_frame(&WORKER, || Vec::with_capacity(9000)))
            .join()
            .unwrap_or_default()
    });
    assert_eq!(block.capacity(), 9000);
    let live = memory::trace_snapshot();
    assert_eq!(after(&live, before, "trace_tracked.worker").count(), 1);
    std::thread::scope(|s| {
        s.spawn(move || drop(block));
    });
    let freed = memory::trace_snapshot();
    memory::disarm_trace();
    assert_eq!(after(&freed, before, "trace_tracked.worker").count(), 0);
}

#[test]
fn a_disarmed_trace_records_nothing() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    memory::disarm_trace();
    let before = memory::trace_mark();
    let kept: Vec<u8> = memory::scoped_frame(&DECODE, || Vec::with_capacity(3000));
    assert!(memory::trace_snapshot().records.is_empty());
    assert_eq!(memory::trace_mark(), before);
    assert!(!memory::trace_status().armed);
    drop(kept);
}

#[test]
fn a_caught_panic_does_not_leave_allocations_untraced() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    memory::arm_trace(TraceConfig::default());
    let before = memory::trace_mark();
    let caught = std::panic::catch_unwind(|| {
        memory::untraced(|| panic!("unwind out of suppressed allocation work"));
    });
    assert!(caught.is_err());
    let suppressed: Vec<u8> = memory::untraced(|| {
        let nested = std::panic::catch_unwind(|| {
            memory::untraced(|| panic!("unwind within an already suppressed scope"));
        });
        assert!(nested.is_err());
        memory::scoped_frame(&SCRATCH, || Vec::with_capacity(7000))
    });
    let kept: Vec<u8> = memory::scoped_frame(&DECODE, || Vec::with_capacity(11_000));
    let trace = memory::trace_snapshot();
    memory::disarm_trace();
    let rows: Vec<_> = after(&trace, before, "trace_tracked.decode").collect();
    assert_eq!(rows.len(), 1, "tracing resumes after unwinding: {rows:?}");
    assert_eq!(rows[0].bytes, 11_000);
    assert_eq!(after(&trace, before, "trace_tracked.scratch").count(), 0);
    drop((kept, suppressed));
}
