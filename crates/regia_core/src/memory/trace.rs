// SPDX-License-Identifier: MPL-2.0
//! Allocation call paths and the allocation trace (ADR-13385).
//!
//! A *call path* is the running thread's stack of memory scopes, outermost first: every
//! [`super::enter`], [`super::enter_owner`] and [`frame`] pushes one entry and its guard pops it.
//! The path lives in fixed, const-initialized thread-local storage, so the allocator reads it
//! without allocating or locking. Paths deeper than [`MAX_PATH_DEPTH`] keep their outermost
//! entries and say they were cut ([`CallPath::truncated`]).
//!
//! The *trace* is off until [`arm_trace`]. While it is armed, the [`super::TaggingAllocator`]
//! records each sampled allocation (sequence number, size, subsystem, owner and call path) in a
//! table that `arm_trace` preallocated, and stores the record's key in the block's header; the
//! block's free removes the record and a reallocation updates its size. So the table holds exactly
//! the sampled allocations that are still live. [`trace_mark`] reads the sequence counter:
//! records with a larger sequence number were allocated after the mark. [`trace_snapshot`] copies
//! the live records out.
//!
//! The table sits behind one lock, taken once per sampled allocation and once per free of a
//! sampled block: a dev tool, like the allocator itself. A thread-local guard keeps the trace's own
//! work (and anything that allocates while the lock is held) out of the table.

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::Subsystem;

/// Entries a [`CallPath`] keeps; deeper paths keep their outermost entries.
pub const MAX_PATH_DEPTH: usize = 16;

/// Named [`CallFrame`]s that get their own id, the unused id 0 included; later ones share the
/// name `frames_full`.
pub const MAX_FRAMES: usize = 1024;

/// Largest table [`arm_trace`] preallocates, in records.
pub const MAX_TRACE_CAPACITY: usize = 1 << 20;

/// Bits of a header key that hold the table slot (plus one); the rest hold the sequence number.
const SLOT_BITS: u32 = 24;
const SLOT_MASK: u64 = (1 << SLOT_BITS) - 1;

/// A path entry is `kind << KIND_SHIFT | index`.
const KIND_SHIFT: u16 = 12;
const INDEX_MASK: u16 = (1 << KIND_SHIFT) - 1;
const KIND_SUBSYSTEM: u16 = 1;
const KIND_OWNER: u16 = 2;
const KIND_FRAME: u16 = 3;

thread_local! {
    /// Scopes open on this thread (may exceed [`MAX_PATH_DEPTH`]; only that many are kept).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static DEPTH: Cell<u8> = const { Cell::new(0) };
    /// The kept entries, outermost first.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static PATH: [Cell<u16>; MAX_PATH_DEPTH] = const { [const { Cell::new(0) }; MAX_PATH_DEPTH] };
    /// Set while this thread runs trace code: allocations and frees it makes then are not traced,
    /// so the trace never waits on its own lock.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static IN_TRACE: Cell<bool> = const { Cell::new(false) };
    /// Set inside [`untraced`]: this thread's new allocations are not sampled (frees still are).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static UNTRACED: Cell<bool> = const { Cell::new(false) };
}

/// The path entry of a subsystem scope.
pub(super) fn subsystem_entry(subsystem: Subsystem) -> u16 {
    (KIND_SUBSYSTEM << KIND_SHIFT) | u16::from(subsystem as u8)
}

/// The path entry of an owner scope (`owner`: the owner's row).
pub(super) fn owner_entry(owner: u8) -> u16 {
    (KIND_OWNER << KIND_SHIFT) | u16::from(owner)
}

/// Pushes `entry` onto this thread's path and returns the depth to restore. An entry equal to the
/// innermost one is not pushed again (a renderer function opening the scope it is already in).
pub(super) fn push(entry: u16) -> u8 {
    DEPTH
        .try_with(|d| {
            let depth = d.get();
            let at = usize::from(depth);
            if at > 0 && at <= MAX_PATH_DEPTH {
                let top = PATH.try_with(|p| p[at - 1].get()).unwrap_or(0);
                if top == entry {
                    return depth;
                }
            }
            if at < MAX_PATH_DEPTH {
                let _ = PATH.try_with(|p| p[at].set(entry));
            }
            d.set(depth.saturating_add(1));
            depth
        })
        .unwrap_or(0)
}

/// Restores this thread's path depth to `depth` (a guard's drop).
pub(super) fn pop_to(depth: u8) {
    let _ = DEPTH.try_with(|d| d.set(depth));
}

/// A named step on the call path, declared as a `static` and entered with [`frame`].
///
/// ```
/// use regia_core::memory::{CallFrame, frame};
/// static BUILD_LUTS: CallFrame = CallFrame::new("atmosphere.build_luts");
/// let _frame = frame(&BUILD_LUTS);
/// ```
#[derive(Debug)]
pub struct CallFrame {
    name: &'static str,
    /// The frame's id, 0 until first entered (or when [`MAX_FRAMES`] is reached).
    id: AtomicU16,
}

impl CallFrame {
    /// A frame called `name` (stable, lowercase, dot-separated). Statics with the same name share
    /// one id.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            id: AtomicU16::new(0),
        }
    }

    /// The frame's name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    fn id(&self) -> u16 {
        match self.id.load(Ordering::Acquire) {
            0 => register_frame(self),
            id => id,
        }
    }
}

static FRAME_NAMES: [OnceLock<&'static str>; MAX_FRAMES] = [const { OnceLock::new() }; MAX_FRAMES];
static NEXT_FRAME: AtomicU16 = AtomicU16::new(1);
static FRAME_REGISTER: Mutex<()> = Mutex::new(());

/// Gives `frame` an id (0 when every id is taken).
fn register_frame(frame: &CallFrame) -> u16 {
    let _guard = FRAME_REGISTER.lock().unwrap_or_else(PoisonError::into_inner);
    let id = frame.id.load(Ordering::Acquire);
    if id != 0 {
        return id;
    }
    let next = NEXT_FRAME.load(Ordering::Acquire);
    let same = (1..next).find(|i| FRAME_NAMES[usize::from(*i)].get() == Some(&frame.name));
    let id = match same {
        Some(id) => id,
        None if usize::from(next) < MAX_FRAMES => {
            let _ = FRAME_NAMES[usize::from(next)].set(frame.name);
            NEXT_FRAME.store(next + 1, Ordering::Release);
            next
        }
        None => return 0,
    };
    frame.id.store(id, Ordering::Release);
    id
}

/// While alive, `frame`'s name is the innermost step of this thread's call path ([`frame`]). Not
/// `Send`: it belongs to the thread that opened it.
#[must_use = "the frame ends when the guard drops"]
pub struct FrameScope {
    previous_depth: u8,
    _thread_bound: PhantomData<*const ()>,
}

impl Drop for FrameScope {
    fn drop(&mut self) {
        pop_to(self.previous_depth);
    }
}

/// Pushes `frame` onto this thread's call path until the guard drops. It changes neither the
/// subsystem nor the owner the thread's allocations count against.
pub fn frame(frame: &'static CallFrame) -> FrameScope {
    let entry = (KIND_FRAME << KIND_SHIFT) | (frame.id() & INDEX_MASK);
    FrameScope {
        previous_depth: push(entry),
        _thread_bound: PhantomData,
    }
}

/// Runs `f` inside a call frame ([`frame`]).
pub fn scoped_frame<R>(call: &'static CallFrame, f: impl FnOnce() -> R) -> R {
    let _frame = frame(call);
    f()
}

/// Runs `f` with this thread's new allocations left out of the trace (frees of traced blocks are
/// still seen). For tools whose own bookkeeping would otherwise show up in the trace they read.
/// The previous suppression state is restored during unwinding as well as on normal return.
pub fn untraced<R>(f: impl FnOnce() -> R) -> R {
    struct RestoreSuppression(bool);

    impl Drop for RestoreSuppression {
        fn drop(&mut self) {
            let _ = UNTRACED.try_with(|u| u.set(self.0));
        }
    }

    let previous = UNTRACED.try_with(|u| u.replace(true)).unwrap_or(false);
    let _restore = RestoreSuppression(previous);
    f()
}

/// The name of a path entry.
fn entry_name(entry: u16) -> &'static str {
    let index = entry & INDEX_MASK;
    match entry >> KIND_SHIFT {
        KIND_SUBSYSTEM => Subsystem::from_tag(u8::try_from(index).unwrap_or(0)).name(),
        KIND_OWNER => u8::try_from(index)
            .ok()
            .and_then(super::owners::owner_name)
            .unwrap_or("unknown_owner"),
        KIND_FRAME => FRAME_NAMES
            .get(usize::from(index))
            .and_then(OnceLock::get)
            .copied()
            .unwrap_or("frames_full"),
        _ => "unknown",
    }
}

/// A thread's stack of memory scopes and call frames at one moment, outermost first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CallPath {
    depth: u8,
    entries: [u16; MAX_PATH_DEPTH],
}

impl CallPath {
    /// The running thread's path.
    #[must_use]
    pub fn current() -> Self {
        let mut path = Self {
            depth: DEPTH.try_with(Cell::get).unwrap_or(0),
            ..Self::default()
        };
        let kept = path.kept();
        let _ = PATH.try_with(|p| {
            for (out, cell) in path.entries[..kept].iter_mut().zip(p.iter()) {
                *out = cell.get();
            }
        });
        path
    }

    fn kept(&self) -> usize {
        usize::from(self.depth).min(MAX_PATH_DEPTH)
    }

    /// Scopes that were open, the cut ones included.
    #[must_use]
    pub fn depth(&self) -> usize {
        usize::from(self.depth)
    }

    /// Whether the path was deeper than [`MAX_PATH_DEPTH`] (the innermost entries are missing).
    #[must_use]
    pub fn truncated(&self) -> bool {
        usize::from(self.depth) > MAX_PATH_DEPTH
    }

    /// Whether no scope was open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.depth == 0
    }

    /// The kept entries' names, outermost first: subsystem names ([`Subsystem::name`]), owner
    /// names ([`super::MemoryOwner::name`]) and frame names ([`CallFrame::name`]).
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.entries[..self.kept()].iter().map(|e| entry_name(*e))
    }
}

/// How [`arm_trace`] samples allocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceConfig {
    /// Live records the table holds (1 to [`MAX_TRACE_CAPACITY`]); sampled allocations past it
    /// are counted as dropped.
    pub capacity: usize,
    /// Allocations smaller than this are not sampled.
    pub min_bytes: u64,
    /// Every `sample_every`-th allocation of at least `min_bytes` is sampled (1: all of them).
    pub sample_every: u64,
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            capacity: 65_536,
            min_bytes: 0,
            sample_every: 1,
        }
    }
}

impl TraceConfig {
    /// The config with each field brought into its range.
    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            capacity: self.capacity.clamp(1, MAX_TRACE_CAPACITY),
            min_bytes: self.min_bytes,
            sample_every: self.sample_every.max(1),
        }
    }
}

/// One table row; `seq == 0` marks a free slot.
#[derive(Clone, Copy, Default)]
struct Record {
    seq: u64,
    bytes: u64,
    tag: u8,
    owner: u8,
    path: CallPath,
}

struct Table {
    records: Vec<Record>,
    /// Free slots, below `records.len()`.
    free: Vec<u32>,
    live: usize,
    config: TraceConfig,
}

static TABLE: Mutex<Option<Table>> = Mutex::new(None);
static ARMED: AtomicBool = AtomicBool::new(false);
/// The last sequence number given out (sequence numbers start at 1 and never repeat in a process).
static SEQ: AtomicU64 = AtomicU64::new(0);
/// Allocations of at least `MIN_BYTES` seen while armed (the sampling counter).
static ELIGIBLE: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static MIN_BYTES: AtomicU64 = AtomicU64::new(0);
static SAMPLE_EVERY: AtomicU64 = AtomicU64::new(1);
static CAPACITY: AtomicUsize = AtomicUsize::new(0);

/// Runs `f` with this thread marked as inside the trace; `None` when it already is (a nested call
/// from an allocation the trace itself made).
fn guarded<R>(f: impl FnOnce() -> R) -> Option<R> {
    match IN_TRACE.try_with(|g| g.replace(true)) {
        Ok(true) => None,
        Ok(false) => {
            let out = f();
            let _ = IN_TRACE.try_with(|g| g.set(false));
            Some(out)
        }
        // Thread teardown: no trace code can be running further up this thread's stack.
        Err(_) => Some(f()),
    }
}

fn lock() -> std::sync::MutexGuard<'static, Option<Table>> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The header key of a new allocation of `bytes` against `tag` and owner row `owner`: 0 when it is
/// not sampled, else the record's sequence number and slot.
#[inline]
pub(super) fn on_alloc(tag: u8, owner: u8, bytes: usize) -> u64 {
    if !ARMED.load(Ordering::Relaxed) {
        return 0;
    }
    on_alloc_armed(tag, owner, bytes)
}

/// [`on_alloc`] while a trace is armed, out of line so the unarmed check inlines into the allocator.
#[cold]
#[inline(never)]
fn on_alloc_armed(tag: u8, owner: u8, bytes: usize) -> u64 {
    let bytes = bytes as u64;
    if bytes < MIN_BYTES.load(Ordering::Relaxed) || UNTRACED.try_with(Cell::get).unwrap_or(false) {
        return 0;
    }
    let n = ELIGIBLE.fetch_add(1, Ordering::Relaxed);
    if !n.is_multiple_of(SAMPLE_EVERY.load(Ordering::Relaxed).max(1)) {
        return 0;
    }
    guarded(|| {
        let path = CallPath::current();
        let mut table = lock();
        let Some(table) = table.as_mut() else {
            return 0;
        };
        let slot = match table.free.pop() {
            Some(slot) => slot as usize,
            None if table.records.len() < table.config.capacity => {
                // Within the capacity `arm_trace` reserved: does not allocate.
                table.records.push(Record::default());
                table.records.len() - 1
            }
            None => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
                return 0;
            }
        };
        let seq = SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        table.records[slot] = Record {
            seq,
            bytes,
            tag,
            owner,
            path,
        };
        table.live += 1;
        (seq << SLOT_BITS) | (slot as u64 + 1)
    })
    .unwrap_or(0)
}

/// The record a header key names, if it is still that block's.
fn record_of(table: &mut Table, key: u64) -> Option<(usize, &mut Record)> {
    let slot = usize::try_from((key & SLOT_MASK).checked_sub(1)?).ok()?;
    let seq = key >> SLOT_BITS;
    let record = table.records.get_mut(slot)?;
    (record.seq != 0 && record.seq & (u64::MAX >> SLOT_BITS) == seq).then_some((slot, record))
}

/// The free of a block whose header key is `key`.
#[inline]
pub(super) fn on_free(key: u64) {
    if key != 0 {
        on_free_traced(key);
    }
}

/// [`on_free`] of a traced block, out of line so the untraced check inlines into the allocator.
#[cold]
#[inline(never)]
fn on_free_traced(key: u64) {
    guarded(|| {
        let mut table = lock();
        let Some(table) = table.as_mut() else {
            return;
        };
        if let Some((slot, record)) = record_of(table, key) {
            *record = Record::default();
            // The free list was reserved at the table's capacity.
            table.free.push(slot as u32);
            table.live -= 1;
        }
    });
}

/// A reallocation of a block whose header key is `key` to `bytes`.
pub(super) fn on_resize(key: u64, bytes: usize) {
    if key == 0 {
        return;
    }
    guarded(|| {
        let mut table = lock();
        if let Some((_, record)) = table.as_mut().and_then(|t| record_of(t, key)) {
            record.bytes = bytes as u64;
        }
    });
}

/// Starts (or restarts, with an empty table) the allocation trace with `config` (clamped to its
/// ranges) and returns the config in force. The table is allocated here, once.
pub fn arm_trace(config: TraceConfig) -> TraceConfig {
    let config = config.clamped();
    let fresh = guarded(|| Table {
        records: Vec::with_capacity(config.capacity),
        free: Vec::with_capacity(config.capacity),
        live: 0,
        config,
    });
    let Some(fresh) = fresh else {
        return config;
    };
    let old = guarded(|| {
        let mut table = lock();
        MIN_BYTES.store(config.min_bytes, Ordering::Relaxed);
        SAMPLE_EVERY.store(config.sample_every, Ordering::Relaxed);
        CAPACITY.store(config.capacity, Ordering::Relaxed);
        ELIGIBLE.store(0, Ordering::Relaxed);
        DROPPED.store(0, Ordering::Relaxed);
        let old = table.replace(fresh);
        ARMED.store(true, Ordering::Release);
        old
    })
    .flatten();
    // Freed outside the lock; its blocks were never traced.
    guarded(move || drop(old));
    config
}

/// Stops the trace and drops its table. Blocks it recorded keep their header keys, which no
/// later table matches (sequence numbers never repeat).
pub fn disarm_trace() {
    ARMED.store(false, Ordering::Release);
    let old = guarded(|| lock().take()).flatten();
    guarded(move || drop(old));
}

/// The trace sequence counter now: a record with a larger [`TracedAllocation::seq`] was allocated
/// after this call.
#[must_use]
pub fn trace_mark() -> u64 {
    SEQ.load(Ordering::Acquire)
}

/// The trace's state ([`trace_status`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceStatus {
    /// Whether the trace is recording.
    pub armed: bool,
    /// The config in force (the last one armed when disarmed).
    pub config: TraceConfig,
    /// Live records in the table.
    pub records: usize,
    /// Sampled allocations that found the table full since it was armed.
    pub dropped: u64,
    /// [`trace_mark`].
    pub mark: u64,
}

/// The trace's state.
#[must_use]
pub fn trace_status() -> TraceStatus {
    let records = guarded(|| lock().as_ref().map_or(0, |t| t.live)).unwrap_or(0);
    TraceStatus {
        armed: ARMED.load(Ordering::Acquire),
        config: TraceConfig {
            capacity: CAPACITY.load(Ordering::Relaxed),
            min_bytes: MIN_BYTES.load(Ordering::Relaxed),
            sample_every: SAMPLE_EVERY.load(Ordering::Relaxed),
        },
        records,
        dropped: DROPPED.load(Ordering::Relaxed),
        mark: trace_mark(),
    }
}

/// One live traced allocation ([`trace_snapshot`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TracedAllocation {
    /// Its sequence number (allocation order, process-wide).
    pub seq: u64,
    /// Its size now.
    pub bytes: u64,
    /// The subsystem it counts against.
    pub subsystem: Subsystem,
    /// The owner it counts against, by name.
    pub owner: Option<&'static str>,
    /// The allocating thread's call path.
    pub path: CallPath,
}

/// The trace's live records at one moment ([`trace_snapshot`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllocationTrace {
    /// Whether the trace was armed.
    pub armed: bool,
    /// [`trace_mark`] when the records were copied.
    pub mark: u64,
    /// Sampled allocations that found the table full.
    pub dropped: u64,
    /// The live records, in sequence order.
    pub records: Vec<TracedAllocation>,
}

/// Copies the trace's live records (empty when it is not armed). The copy is made while the table
/// is locked, so other threads' traced allocations wait for it.
#[must_use]
pub fn trace_snapshot() -> AllocationTrace {
    let copied = guarded(|| {
        let table = lock();
        let mark = trace_mark();
        let Some(table) = table.as_ref() else {
            return (mark, Vec::new());
        };
        let mut rows: Vec<Record> = Vec::with_capacity(table.live);
        rows.extend(table.records.iter().filter(|r| r.seq != 0).copied());
        (mark, rows)
    });
    let Some((mark, rows)) = copied else {
        return AllocationTrace::default();
    };
    let mut records: Vec<TracedAllocation> = rows
        .iter()
        .map(|r| TracedAllocation {
            seq: r.seq,
            bytes: r.bytes,
            subsystem: Subsystem::from_tag(r.tag),
            owner: super::owners::owner_name(r.owner),
            path: r.path,
        })
        .collect();
    records.sort_unstable_by_key(|r| r.seq);
    AllocationTrace {
        armed: ARMED.load(Ordering::Acquire),
        mark,
        dropped: DROPPED.load(Ordering::Relaxed),
        records,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::{MemoryOwner, enter, enter_owner};

    /// The trace is process-wide: tests that arm it take this lock.
    pub(crate) static TRACE_TESTS: Mutex<()> = Mutex::new(());

    fn names(path: &CallPath) -> Vec<&'static str> {
        path.names().collect()
    }

    #[test]
    fn call_paths_nest_name_each_scope_and_truncate_deep_stacks() {
        static OWNER: MemoryOwner = MemoryOwner::new(Subsystem::Render, "render.trace_path_test");
        static STEP: CallFrame = CallFrame::new("trace_test.step");
        static DEEP: CallFrame = CallFrame::new("trace_test.deep");
        let outside = CallPath::current();
        {
            let _scene = enter(Subsystem::Scene);
            let _owner = enter_owner(&OWNER);
            // Same subsystem as the owner: the owner stays and no entry repeats.
            let _render = enter(Subsystem::Render);
            let _step = frame(&STEP);
            let path = CallPath::current();
            assert_eq!(
                names(&path)[outside.depth()..],
                ["scene", "render.trace_path_test", "trace_test.step"]
            );
            assert!(!path.truncated());
        }
        assert_eq!(CallPath::current(), outside);
        {
            let guards: Vec<FrameScope> = (0..MAX_PATH_DEPTH + 4)
                .map(|i| if i % 2 == 0 { frame(&DEEP) } else { frame(&STEP) })
                .collect();
            let path = CallPath::current();
            assert_eq!(path.depth(), outside.depth() + MAX_PATH_DEPTH + 4);
            assert!(path.truncated());
            assert_eq!(path.names().count(), MAX_PATH_DEPTH);
            // Innermost first, as scopes end.
            for guard in guards.into_iter().rev() {
                drop(guard);
            }
        }
        assert_eq!(CallPath::current(), outside);
    }
}
